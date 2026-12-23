//! Programs started and left to run by themselves, also from code that draws the screen.

use std::io;
use std::process::{Child, Command};
use std::sync::mpsc;
use std::thread;

/// Starts `command` without waiting for it to end. A thread reaps it when it does, so a view that
/// stays open leaves no dead process behind; a program that outlives this process is not touched.
///
/// The thread is started first: when it can't be, nothing runs that nobody would reap.
pub(crate) fn start(command: &mut Command) -> io::Result<()> {
    let (started, starting) = mpsc::channel::<Child>();
    thread::Builder::new().spawn(move || {
        if let Ok(mut child) = starting.recv() {
            let _ = child.wait();
        }
    })?;
    let child = command.spawn()?;
    started.send(child).expect("the thread waits for the child");
    Ok(())
}
