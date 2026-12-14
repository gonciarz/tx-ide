//! Native aggregate CPU and memory sampling for tmux's status-right (`--tx-sysres`).
//! Runs before `sdk::main` opens `TxCore` or parses config so each status refresh takes ~2 ms
//! instead of spawning `top -l 1` (~400 ms on macOS).

use std::fs;
use std::path::PathBuf;

/// Prints `CPU #[bold]N%#[nobold]  MEM #[bold]M%#[nobold]` to stdout.
pub fn print_status() -> Result<(), String> {
    let (cpu_percentage, memory_percentage) = sample()?;
    print!("CPU #[bold]{cpu_percentage}%#[nobold]  MEM #[bold]{memory_percentage}%#[nobold]");
    Ok(())
}

fn state_file_path() -> PathBuf {
    if let Ok(tmux) = std::env::var("TMUX")
        && let Some(socket) = tmux.split(',').next()
        && !socket.is_empty()
    {
        return PathBuf::from(format!("{socket}.system-resources"));
    }
    let runtime = std::env::var_os("TX_RUNTIME_DIR")
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let uid = unsafe { libc::geteuid() };
    runtime.join(format!("tx-ide-system-resources-{uid}"))
}

fn cpu_percentage_from_ticks(total_ticks: u64, idle_ticks: u64) -> u64 {
    let state_path = state_file_path();
    let mut percentage = if total_ticks > 0 {
        let busy_ticks = total_ticks.saturating_sub(idle_ticks);
        (busy_ticks * 100 + total_ticks / 2) / total_ticks
    } else {
        0
    };

    if let Ok(previous) = fs::read_to_string(&state_path) {
        let mut parts = previous.split_whitespace();
        if let (Some(previous_total), Some(previous_idle)) = (
            parts.next().and_then(|value| value.parse::<u64>().ok()),
            parts.next().and_then(|value| value.parse::<u64>().ok()),
        ) {
            let elapsed_total = total_ticks.saturating_sub(previous_total);
            let elapsed_idle = idle_ticks.saturating_sub(previous_idle);
            if elapsed_total > 0 && elapsed_idle <= elapsed_total {
                let elapsed_busy = elapsed_total - elapsed_idle;
                percentage = (elapsed_busy * 100 + elapsed_total / 2) / elapsed_total;
            }
        }
    }

    let _ = fs::write(&state_path, format!("{total_ticks} {idle_ticks}\n"));
    percentage.min(100)
}

#[cfg(target_os = "macos")]
fn sample() -> Result<(u64, u64), String> {
    const HOST_CPU_LOAD_INFO: i32 = 3;
    const HOST_VM_INFO64: i32 = 4;
    const KERN_SUCCESS: i32 = 0;

    #[repr(C)]
    struct HostCpuLoadInfo {
        cpu_ticks: [u32; 4], // [USER, SYSTEM, IDLE, NICE]
    }

    // Rev1 layout of `<mach/vm_statistics.h>` `struct vm_statistics64`.
    #[repr(C)]
    #[derive(Default)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics64(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
    }

    let host = unsafe { mach_host_self() };

    let mut cpu_info = HostCpuLoadInfo { cpu_ticks: [0; 4] };
    let mut cpu_count =
        (std::mem::size_of::<HostCpuLoadInfo>() / std::mem::size_of::<i32>()) as u32;
    let cpu_result = unsafe {
        host_statistics64(
            host,
            HOST_CPU_LOAD_INFO,
            (&mut cpu_info as *mut HostCpuLoadInfo).cast::<i32>(),
            &mut cpu_count,
        )
    };
    if cpu_result != KERN_SUCCESS {
        return Err(format!(
            "host_statistics64(HOST_CPU_LOAD_INFO) failed: {cpu_result}"
        ));
    }
    let total_ticks: u64 = cpu_info
        .cpu_ticks
        .iter()
        .map(|ticks| u64::from(*ticks))
        .sum();
    let idle_ticks = u64::from(cpu_info.cpu_ticks[2]);
    let cpu_percentage = cpu_percentage_from_ticks(total_ticks, idle_ticks);

    let mut vm_info = VmStatistics64::default();
    let mut vm_count = (std::mem::size_of::<VmStatistics64>() / std::mem::size_of::<i32>()) as u32;
    let vm_result = unsafe {
        host_statistics64(
            host,
            HOST_VM_INFO64,
            (&mut vm_info as *mut VmStatistics64).cast::<i32>(),
            &mut vm_count,
        )
    };
    if vm_result != KERN_SUCCESS {
        return Err(format!(
            "host_statistics64(HOST_VM_INFO64) failed: {vm_result}"
        ));
    }

    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    let mut memory_total_bytes: u64 = 0;
    let mut length = std::mem::size_of::<u64>();
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    let sysctl_result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut memory_total_bytes as *mut u64).cast::<libc::c_void>(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if sysctl_result != 0 || memory_total_bytes == 0 {
        return Err("sysctl(HW_MEMSIZE) failed".into());
    }

    // Match Activity Monitor's "memory used": active + wired + compressed pages.
    let used_pages = u64::from(vm_info.active_count)
        + u64::from(vm_info.wire_count)
        + u64::from(vm_info.compressor_page_count);
    let used_bytes = used_pages.saturating_mul(page_size);
    let memory_percentage =
        ((used_bytes.saturating_mul(100) + memory_total_bytes / 2) / memory_total_bytes).min(100);

    Ok((cpu_percentage, memory_percentage))
}

#[cfg(not(target_os = "macos"))]
fn sample() -> Result<(u64, u64), String> {
    let stat =
        fs::read_to_string("/proc/stat").map_err(|error| format!("read /proc/stat: {error}"))?;
    let first_line = stat.lines().next().ok_or("empty /proc/stat")?;
    let ticks: Vec<u64> = first_line
        .split_whitespace()
        .skip(1)
        .filter_map(|value| value.parse().ok())
        .collect();
    let total_ticks: u64 = ticks.iter().sum();
    let idle_ticks = ticks.get(3).copied().unwrap_or(0) + ticks.get(4).copied().unwrap_or(0);
    let cpu_percentage = cpu_percentage_from_ticks(total_ticks, idle_ticks);

    let meminfo = fs::read_to_string("/proc/meminfo")
        .map_err(|error| format!("read /proc/meminfo: {error}"))?;
    let mut memory_total_kb = 0u64;
    let mut memory_available_kb = 0u64;
    for line in meminfo.lines() {
        let mut parts = line.split_whitespace();
        match (
            parts.next(),
            parts.next().and_then(|v| v.parse::<u64>().ok()),
        ) {
            (Some("MemTotal:"), Some(value)) => memory_total_kb = value,
            (Some("MemAvailable:"), Some(value)) => memory_available_kb = value,
            _ => {}
        }
        if memory_total_kb > 0 && memory_available_kb > 0 {
            break;
        }
    }
    let memory_percentage = if memory_total_kb > 0 {
        let used_kb = memory_total_kb.saturating_sub(memory_available_kb);
        ((used_kb * 100 + memory_total_kb / 2) / memory_total_kb).min(100)
    } else {
        0
    };

    Ok((cpu_percentage, memory_percentage))
}
