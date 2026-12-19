-- tx-tour: a code tour as session-local diagnostics plus ordered quickfix navigation.
-- `require("tx-tour")(stops_path)` loads a Lua file returning the ordered stops
-- ({file, line, label, message, severity}) and opens at stop 1. Spawned by
-- `tx artifact open` on a tour artifact, or applied into a running nvim over RPC
-- by the tx-code-tours skill's apply_tour.py.
local clear_active
local cleared_list

local function quickfix_version(id)
  return vim.fn.getqflist({ id = id, changedtick = 0 }).changedtick
end

-- A buffer-local mapping can hide the global mapping that the tour replaces.
local function global_mappings()
  local mappings = {}
  for _, mapping in ipairs(vim.fn.maplist()) do
    if mapping.buffer == 0 and (mapping.mode == "n" or mapping.mode == " ") then
      mappings[mapping.lhsraw] = mapping
    end
  end
  return mappings
end

local function select_quickfix(id)
  local target = vim.fn.getqflist({ id = id, nr = 0 }).nr
  if target and target > 0 then
    local offset = target - vim.fn.getqflist({ nr = 0 }).nr
    if offset ~= 0 then
      vim.cmd(("silent %s %d"):format(offset > 0 and "cnewer" or "colder", math.abs(offset)))
    end
  end
end

return function(stops_path)
  local tour_stops = dofile(stops_path)
  if clear_active then
    clear_active()
  end
  local namespace = vim.api.nvim_create_namespace("tx_code_tour")
  vim.diagnostic.reset(namespace)

  local diagnostics_by_buffer = {}
  local quickfix_items = {}

  for _, stop in ipairs(tour_stops) do
    local buffer_number = vim.fn.bufadd(stop.file)
    vim.fn.bufload(buffer_number)
    diagnostics_by_buffer[buffer_number] = diagnostics_by_buffer[buffer_number] or {}
    table.insert(diagnostics_by_buffer[buffer_number], {
      lnum = stop.line - 1,
      col = 0,
      severity = vim.diagnostic.severity[stop.severity],
      message = stop.message,
      source = "tour",
      user_data = { tour_label = stop.label },
    })
    table.insert(quickfix_items, {
      filename = stop.file,
      lnum = stop.line,
      col = 1,
      text = stop.label .. " — " .. vim.split(stop.message, "\n")[1],
    })
  end

  for buffer_number, diagnostics in pairs(diagnostics_by_buffer) do
    vim.diagnostic.set(namespace, buffer_number, diagnostics)
  end

  vim.diagnostic.config({
    virtual_text = {
      prefix = "▸",
      spacing = 2,
      format = function(diagnostic)
        return diagnostic.user_data.tour_label
      end,
    },
    signs = true,
    underline = false,
    float = {
      border = "rounded",
      source = false,
      max_width = 80,
      max_height = 30,
      wrap = true,
    },
  }, namespace)

  local tour_state = {
    index = 1,
    namespace = namespace,
    stops = tour_stops,
  }

  -- Reuse the cleared slot unless someone has edited it. Appending on every
  -- refresh would eventually evict the operator's lists from quickfix history.
  local previous_list = vim.fn.getqflist({ id = 0 }).id
  if cleared_list and quickfix_version(cleared_list.id) == cleared_list.version then
    select_quickfix(cleared_list.id)
    vim.fn.setqflist({}, "r", { title = "Code tour", items = quickfix_items })
  else
    vim.fn.setqflist({}, " ", { nr = "$", title = "Code tour", items = quickfix_items })
  end
  cleared_list = nil
  local tour_list = vim.fn.getqflist({ id = 0 }).id
  local tour_version = quickfix_version(tour_list)

  local function open_stop(index)
    if index < 1 or index > #tour_state.stops then
      vim.notify("No more tour stops", vim.log.levels.INFO)
      return
    end

    tour_state.index = index
    local stop = tour_state.stops[index]
    vim.cmd("noswapfile edit " .. vim.fn.fnameescape(stop.file))
    -- A stale stop past the end of the file lands on the last line instead of failing.
    local last_line = vim.api.nvim_buf_line_count(0)
    local line = stop.line
    if line > last_line then
      vim.notify(
        string.format("Tour stop %s points past the end of %s (line %d of %d)", stop.label, stop.file, stop.line, last_line),
        vim.log.levels.WARN
      )
      line = last_line
    end
    vim.api.nvim_win_set_cursor(0, { line, 0 })
    vim.cmd("normal! zz")
  end

  local function current_index()
    local current_file = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(0), ":p")
    local current_line = vim.api.nvim_win_get_cursor(0)[1]
    for index, stop in ipairs(tour_state.stops) do
      if stop.file == current_file and stop.line == current_line then
        return index
      end
    end
    return tour_state.index
  end

  local previous = global_mappings()
  local bindings = {}
  local function bind(key, callback, options)
    local raw = vim.api.nvim_replace_termcodes(key, true, true, true)
    bindings[raw] = { previous = previous[raw], callback = callback }
    vim.keymap.set("n", key, callback, options)
  end

  bind("]n", function()
    open_stop(current_index() + vim.v.count1)
  end, { desc = "Next tour stop" })
  bind("[n", function()
    open_stop(current_index() - vim.v.count1)
  end, { desc = "Previous tour stop" })
  bind("<leader>cn", function()
    vim.diagnostic.open_float(nil, {
      namespace = namespace,
      scope = "line",
      border = "rounded",
      source = false,
    })
  end, { desc = "Show tour note" })
  bind("<leader>cN", function()
    open_stop(1)
  end, { desc = "Restart code tour" })
  bind("<leader>cl", function()
    select_quickfix(tour_list)
    vim.cmd("copen")
    vim.wo.wrap = true
  end, { desc = "List tour stops" })

  clear_active = function()
    vim.diagnostic.reset(namespace)
    local current = global_mappings()
    for raw, binding in pairs(bindings) do
      local mapping = current[raw]
      if mapping and mapping.callback == binding.callback then
        vim.keymap.del("n", mapping.lhs)
        if binding.previous then
          vim.fn.mapset("n", false, binding.previous)
        end
      end
    end

    -- The "f" action would free the operator's entire quickfix history.
    local selected = vim.fn.getqflist({ id = 0 }).id
    if quickfix_version(tour_list) == tour_version then
      vim.fn.setqflist({}, "r", { id = tour_list, items = {}, title = "" })
      cleared_list = { id = tour_list, version = quickfix_version(tour_list) }
      if selected == tour_list and previous_list ~= 0 then
        select_quickfix(previous_list)
      end
    end
    vim.api.nvim_del_user_command("TourClear")
    clear_active = nil
  end
  vim.api.nvim_create_user_command("TourClear", clear_active, {})

  open_stop(1)
  return "tour applied"
end
