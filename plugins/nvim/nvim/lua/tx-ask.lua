-- Ask a live tx agent about the code under the cursor.
--
--   <leader>aQ  queue a question here, to send with the rest later
--   <leader>aq  review queued questions, their source, and the target chat
--
-- Returns { queue = ..., review = ... } so configs (such as config/nvim, which
-- binds q and <M-q>) can add shorter bindings alongside the defaults.
--
-- Queued questions are ephemeral: a virtual "? Qn queued" marker sits at the end
-- of the line, and nothing is ever written to the file -- that is what AINotes are
-- for. Sending is the ONLY thing that empties the queue, so a mistyped or
-- abandoned prompt can never cost the operator questions they had banked.
--
-- Delivery goes through `tx send --via <label> <id> -- <body>` for local agents and
-- `tx remote send --via <label> <host>:<agent> -- <body>` for remote agents, both of
-- which wrap the body in the <from-user session="<label>"> operator envelope. The
-- label is the tmux session hosting this nvim when it is a tx-client view (@tx-view),
-- else the remote artifact reference or the buffer's file name. The argv form of
-- vim.system runs no shell, so a question containing quotes or $ reaches the target
-- verbatim.
--
-- Agent discovery merges local live agents (`tx ls --json`) with cached remote agents
-- (`<TX_CACHE_DIR>/remotes/<host>.json`) and, in a remote artifact view, its owner
-- (`@tx-remote-artifact-owner`) without blocking on SSH.

local MAX_QUOTED_LINE_WIDTH = 200

local function tx_binary()
  if vim.env.TX_BIN and vim.env.TX_BIN ~= "" then
    return vim.env.TX_BIN
  end
  return "tx"
end

local function tx_cache_directory()
  if vim.env.TX_CACHE_DIR and vim.env.TX_CACHE_DIR ~= "" then
    return vim.env.TX_CACHE_DIR
  end
  local base = (vim.env.XDG_CACHE_HOME and vim.env.XDG_CACHE_HOME ~= "")
    and vim.env.XDG_CACHE_HOME
    or (vim.env.HOME .. "/.cache")
  local appname = (vim.env.TX_APPNAME and vim.env.TX_APPNAME ~= "")
    and vim.env.TX_APPNAME
    or "tx-ide"
  return base .. "/" .. appname
end

local function non_empty_string(value)
  if type(value) == "string" and value ~= "" then
    return value
  end
  return nil
end

local function read_json_file(path)
  if vim.fn.filereadable(path) ~= 1 then
    return nil
  end
  local content = table.concat(vim.fn.readfile(path), "\n")
  local ok, decoded = pcall(vim.json.decode, content)
  if not ok or type(decoded) ~= "table" then
    return nil
  end
  return decoded
end

-- Snacks.input can return several lines; nvim_buf_set_lines rejects a newline in a line.
local function flatten(text)
  return (vim.trim(text):gsub("%s*\n%s*", " "))
end

local function truncate_text(text, width)
  text = flatten(text)
  if vim.fn.strdisplaywidth(text) <= width then
    return text
  end
  local character_count = math.max(vim.fn.strchars(text) - 1, 0)
  local truncated = vim.fn.strcharpart(text, 0, character_count)
  while character_count > 0 and vim.fn.strdisplaywidth(truncated) > width - 1 do
    character_count = character_count - 1
    truncated = vim.fn.strcharpart(text, 0, character_count)
  end
  return truncated .. "…"
end

-- the live local agents, as tx lists them
local function live_agents()
  local result = vim.system({ tx_binary(), "ls", "--json" }, { text = true }):wait()
  if result.code ~= 0 then
    vim.notify("tx ls --json failed: " .. vim.trim(result.stderr or ""), vim.log.levels.ERROR)
    return {}
  end
  local ok, decoded = pcall(vim.json.decode, result.stdout or "")
  if not ok or type(decoded) ~= "table" then
    return {}
  end
  return decoded
end

-- the agent this nvim runs in, when it runs in one
local function me(agents)
  for _, agent in ipairs(agents) do
    if agent.id == vim.env.TX_SESSION_ID then
      return agent
    end
  end
  return nil
end

local function make_remote_target(host, agent_name, remote_tag, agent_tags, working_directory)
  local qualified = host .. ":" .. agent_name
  local effective_tag = non_empty_string(remote_tag) or ("remote:" .. host)
  local tags = { effective_tag }
  if type(agent_tags) == "table" then
    for _, tag in ipairs(agent_tags) do
      if type(tag) == "string" and tag ~= "" and tag ~= effective_tag then
        tags[#tags + 1] = tag
      end
    end
  end
  return {
    id = "remote:" .. qualified,
    name = qualified,
    target = qualified,
    host = host,
    agent_name = agent_name,
    tags = tags,
    working_directory = non_empty_string(working_directory),
    sibling = false,
    remote = true,
  }
end

-- Pure local-disk read of cached remote agents under <TX_CACHE_DIR>/remotes/<host>.json.
local function cached_remote_agents(remote_context)
  local remotes_directory = tx_cache_directory():gsub("/+$", "") .. "/remotes"
  local list = {}
  local seen = {}
  local loaded_hosts = {}

  local function add_target(target)
    if not seen[target.target] then
      seen[target.target] = true
      list[#list + 1] = target
    end
  end

  if vim.fn.isdirectory(remotes_directory) == 1 then
    for _, path in ipairs(vim.fn.globpath(remotes_directory, "*.json", false, true)) do
      if not path:match("%-timeline%.json$") then
        local cache = read_json_file(path)
        local host = cache and non_empty_string(cache.host)
        if host and type(cache.agents) == "table" then
          loaded_hosts[host] = true
          for _, entry in ipairs(cache.agents) do
            local agent = type(entry) == "table" and entry.agent or nil
            local agent_name = type(agent) == "table" and non_empty_string(agent.name) or nil
            if agent_name and agent.state ~= "ended" then
              local entry_host = non_empty_string(entry.host) or host
              add_target(make_remote_target(
                entry_host,
                agent_name,
                entry.remote_tag,
                agent.tags,
                agent.working_directory
              ))
            end
          end
        end
      end
    end
  end

  -- Cold-cache fallback for a remote artifact's host: read live_agents from any
  -- artifacts-menu-*.json cache written by `prefix+a` and kick off an async sync.
  if remote_context and remote_context.host then
    local host = remote_context.host
    if not loaded_hosts[host] then
      local host_directory = remotes_directory .. "/" .. host
      if vim.fn.isdirectory(host_directory) == 1 then
        for _, menu_path in ipairs(vim.fn.globpath(host_directory, "artifacts-menu-*.json", false, true)) do
          local menu_cache = read_json_file(menu_path)
          if menu_cache and type(menu_cache.live_agents) == "table" then
            for _, agent in ipairs(menu_cache.live_agents) do
              local agent_name = type(agent) == "table" and non_empty_string(agent.name) or nil
              if agent_name and agent.state ~= "ended" then
                add_target(make_remote_target(
                  host,
                  agent_name,
                  menu_cache.remote_tag,
                  agent.tags,
                  agent.working_directory
                ))
              end
            end
          end
        end
      end
    end
    local owner_was_missing = remote_context.owner and not seen[remote_context.owner] or false
    if owner_was_missing then
      local owner_host, owner_agent = remote_context.owner:match("^([^:]+):(.+)$")
      if owner_host and owner_agent then
        add_target(make_remote_target(owner_host, owner_agent))
      end
    end
    if not loaded_hosts[host] or owner_was_missing then
      vim.system({ tx_binary(), "_remote-sync", "--host", host }, { text = true })
    end
  end

  return list
end

local function target_rank(target, remote_context)
  if remote_context and remote_context.host then
    if target.remote and remote_context.owner and target.target == remote_context.owner then
      return 1
    end
    if target.remote and target.host == remote_context.host then
      return 2
    end
    if not target.remote and target.sibling then
      return 3
    end
    if not target.remote then
      return 4
    end
    return 5
  end
  if not target.remote and target.sibling then
    return 1
  end
  if not target.remote then
    return 2
  end
  return 3
end

-- every live local agent (but me) plus cached remote agents, sorted for the active context
local function targets(remote_context)
  local agents = live_agents()
  local self_agent = me(agents) or {}
  local my_tags = self_agent.tags or {}
  local list = {}
  for _, agent in ipairs(agents) do
    if agent.id ~= self_agent.id then
      local shared = false
      for _, tag in ipairs(agent.tags or {}) do
        if vim.tbl_contains(my_tags, tag) then
          shared = true
        end
      end
      list[#list + 1] = {
        id = agent.id,
        name = agent.name,
        tags = agent.tags or {},
        working_directory = agent.working_directory,
        sibling = shared,
        remote = false,
      }
    end
  end
  for _, remote_target in ipairs(cached_remote_agents(remote_context)) do
    list[#list + 1] = remote_target
  end
  table.sort(list, function(left, right)
    local left_rank = target_rank(left, remote_context)
    local right_rank = target_rank(right, remote_context)
    if left_rank ~= right_rank then
      return left_rank < right_rank
    end
    return left.name < right.name
  end)
  return list
end

-- Metadata of the tx-client view hosting this nvim, if any.
local function view_metadata()
  if not vim.env.TMUX_PANE then
    return nil
  end
  local result = vim.system({
    "tmux",
    "display-message",
    "-p",
    "-t",
    vim.env.TMUX_PANE,
    "#{session_name}\t#{@tx-view}\t#{@tx-view-parent}\t#{@tx-view-bound}\t#{@tx-remote-artifact-owner}",
  }, { text = true }):wait()
  if result.code ~= 0 then
    return nil
  end
  local line = (result.stdout or ""):gsub("\r?\n$", "")
  local fields = vim.split(line, "\t", { plain = true })
  if fields[2] ~= "1" then
    return nil
  end
  local bound = non_empty_string(fields[4])
  local remote_owner = non_empty_string(fields[5])
  local remote_artifact_host, remote_artifact_id
  if bound then
    remote_artifact_host, remote_artifact_id = bound:match("^remote%-artifact:([^:]+):(.+)$")
  end
  local remote_owner_host, remote_owner_agent
  if remote_owner then
    remote_owner_host, remote_owner_agent = remote_owner:match("^([^:]+):(.+)$")
  end
  return {
    session_name = fields[1],
    parent_id = non_empty_string(fields[3]),
    bound = bound,
    remote_artifact_host = remote_artifact_host,
    remote_artifact_id = remote_artifact_id,
    remote_owner = remote_owner,
    remote_owner_host = remote_owner_host,
    remote_owner_agent = remote_owner_agent,
  }
end

-- Remote artifact metadata for `file`, from the local mirror path / sibling `.meta.json`
-- and the hosting view's `@tx-view-bound` / `@tx-remote-artifact-owner` options.
local function remote_artifact_for_file(file, metadata)
  local real_file = file and file ~= "" and vim.fn.resolve(file) or ""
  local real_remotes = vim.fn.resolve(tx_cache_directory()):gsub("/+$", "") .. "/remotes/"
  local path_host, path_artifact_id
  if real_file ~= "" and vim.startswith(real_file, real_remotes) then
    local relative = real_file:sub(#real_remotes + 1)
    path_host, path_artifact_id = relative:match("^([^/]+)/artifacts/([^/]+)/")
  end

  local directory = file and file ~= "" and vim.fn.fnamemodify(file, ":h") or nil
  local meta = directory and read_json_file(directory .. "/.meta.json") or nil

  local host = path_host
  local artifact_id = path_artifact_id
  if (not host or not artifact_id) and metadata and metadata.remote_artifact_host and metadata.remote_artifact_id then
    local meta_host = meta and non_empty_string(meta.host)
    local meta_id = meta and non_empty_string(meta.id)
    if meta_host == metadata.remote_artifact_host and meta_id == metadata.remote_artifact_id then
      host = metadata.remote_artifact_host
      artifact_id = metadata.remote_artifact_id
    end
  end

  if not host or not artifact_id then
    return nil
  end

  local owner
  if metadata and metadata.remote_owner and metadata.remote_owner_host == host then
    owner = metadata.remote_owner
  end

  return {
    host = host,
    id = artifact_id,
    title = meta and non_empty_string(meta.title) or nil,
    filename = meta and non_empty_string(meta.filename) or nil,
    kind = meta and non_empty_string(meta.kind) or nil,
    owner = owner,
  }
end

local function format_remote_artifact_reference(remote_artifact)
  if remote_artifact.title then
    return ("artifact %s (%q)"):format(remote_artifact.id, remote_artifact.title)
  end
  if remote_artifact.filename then
    return ("artifact %s (%s)"):format(remote_artifact.id, remote_artifact.filename)
  end
  return ("artifact %s"):format(remote_artifact.id)
end

local function remote_artifact_display_name(remote_artifact)
  local label = remote_artifact.title or remote_artifact.filename or remote_artifact.id:sub(1, 8)
  return ("%s:%s"):format(remote_artifact.host, label)
end

-- Where questions come from: the tx-client view hosting this nvim, else the remote
-- artifact reference or the file they were asked in (the first one's, when they span
-- several). An unnamed buffer is "nvim".
local function via_label(first_context, metadata)
  metadata = metadata or view_metadata()
  if metadata then
    return metadata.session_name
  end
  if first_context.remote_artifact then
    return ("%s:%s"):format(first_context.remote_artifact.host, first_context.remote_artifact.id:sub(1, 8))
  end
  local name = vim.fn.fnamemodify(first_context.file, ":t")
  return name ~= "" and name or "nvim"
end

local function path_matches_directory(path, directory)
  if not path or path == "" or not directory or directory == "" then
    return false
  end
  local normalized_directory = directory:gsub("/+$", "")
  return path == normalized_directory or vim.startswith(path, normalized_directory .. "/")
end

-- Default chat selection: last target, else the remote artifact's owner, else this
-- view's parent agent, else the local agent whose worktree owns the file or cwd, else
-- the first sorted target.
local function default_chat_index(target_list, first_context, metadata)
  if vim.g.tx_ask_target then
    for position, target in ipairs(target_list) do
      if target.id == vim.g.tx_ask_target then
        return position
      end
    end
  end
  local metadata_remote_owner = metadata
      and (not first_context.remote_artifact or metadata.remote_owner_host == first_context.remote_artifact.host)
      and metadata.remote_owner
    or nil
  local remote_owner = (first_context.remote_artifact and first_context.remote_artifact.owner) or metadata_remote_owner
  if remote_owner then
    for position, target in ipairs(target_list) do
      if target.remote and target.target == remote_owner then
        return position
      end
    end
  end
  if metadata and metadata.parent_id then
    for position, target in ipairs(target_list) do
      if not target.remote and target.id == metadata.parent_id then
        return position
      end
    end
  end
  if not first_context.remote_artifact then
    local working_directory = vim.fn.getcwd()
    local matched_position
    local matched_length = 0
    for position, target in ipairs(target_list) do
      local candidate = not target.remote and target.working_directory or nil
      if
        candidate
        and #candidate > matched_length
        and (
          path_matches_directory(first_context.file, candidate)
          or path_matches_directory(working_directory, candidate)
        )
      then
        matched_position = position
        matched_length = #candidate
      end
    end
    if matched_position then
      return matched_position
    end
  end
  return 1
end

local function build_send_command(target, label, body)
  if target.remote then
    return { tx_binary(), "remote", "send", "--via", label, target.target, "--", body }
  end
  return { tx_binary(), "send", "--via", label, target.id, "--", body }
end

-- on_sent runs only when tx accepted the message, so a failed send leaves the
-- queue intact rather than swallowing questions the operator has to retype
local function send(target, label, body, on_sent)
  local command = build_send_command(target, label, body)
  local error_prefix = target.remote and "tx remote send failed: " or "tx send failed: "
  vim.system(command, { text = true }, function(result)
    vim.schedule(function()
      if result.code ~= 0 then
        local why = vim.trim(result.stderr or "")
        vim.notify(error_prefix .. why, vim.log.levels.ERROR)
        return
      end
      on_sent()
    end)
  end)
end

-- The context line for a question: file:line plus the cursor word, or the visual
-- range plus the selected text. For a remote artifact mirror, maps to the remote
-- artifact ID (plus title/filename), line or range, and the quoted line or selection.
local function context()
  local mode = vim.fn.mode()
  local buffer = vim.api.nvim_get_current_buf()
  local file = vim.fn.expand("%:p")
  local metadata = view_metadata()
  local remote_artifact = remote_artifact_for_file(file, metadata)
  local display_file = remote_artifact and remote_artifact_display_name(remote_artifact) or vim.fn.expand("%:.")
  local location_prefix = remote_artifact and format_remote_artifact_reference(remote_artifact) or display_file
  if mode:match("[vV\022]") then
    local from, to = vim.fn.getpos("v"), vim.fn.getpos(".")
    local lines = vim.fn.getregion(from, to, { type = mode })
    local first, last = math.min(from[2], to[2]), math.max(from[2], to[2])
    -- "nx", not "n": without the x the <Esc> is only QUEUED, so it arrives after
    -- vim.ui.input has opened and knocks the prompt out of insert mode -- the
    -- operator's first keystrokes then go nowhere. x flushes it here instead.
    vim.api.nvim_feedkeys(vim.api.nvim_replace_termcodes("<Esc>", true, false, true), "nx", false)
    return {
      text = ("%s:%d-%d | %s"):format(location_prefix, first, last, table.concat(lines, "\\n")),
      display_file = display_file,
      buffer = buffer,
      file = file,
      line = first,
      end_line = last,
      remote_artifact = remote_artifact,
    }
  end
  local line = vim.fn.line(".")
  if remote_artifact then
    local quoted_line = truncate_text(vim.api.nvim_get_current_line(), MAX_QUOTED_LINE_WIDTH)
    local where = ("%s:%d"):format(location_prefix, line)
    if quoted_line ~= "" then
      where = where .. (" | %q"):format(quoted_line)
    end
    return {
      text = where,
      display_file = display_file,
      buffer = buffer,
      file = file,
      line = line,
      remote_artifact = remote_artifact,
    }
  end
  -- expand("<cword>") RAISES E348 on a blank or whitespace-only line, which is most of the
  -- lines in a file -- there is no word to name, and file:line is context enough on its own.
  local found, word = pcall(vim.fn.expand, "<cword>")
  local where = ("%s:%d"):format(display_file, line)
  if found and word ~= "" then
    where = where .. (" | word: %s"):format(word)
  end
  return { text = where, display_file = display_file, buffer = buffer, file = file, line = line }
end

-- The queue: questions banked with <leader>aQ (or config/nvim's q), flushed by <leader>aq (or <M-q>).
local namespace = vim.api.nvim_create_namespace("tx_ask_queue")
local queue = {}

local function mark_queued(buffer, line, position)
  -- the line can be gone by now if the buffer was edited after queueing
  pcall(vim.api.nvim_buf_set_extmark, buffer, namespace, line - 1, 0, {
    virt_text = { { ("  ? Q%d queued"):format(position), "DiagnosticVirtualTextHint" } },
    virt_text_pos = "eol",
  })
end

local function clear_queue_marks()
  for _, buffer in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_is_valid(buffer) then
      vim.api.nvim_buf_clear_namespace(buffer, namespace, 0, -1)
    end
  end
end

local function replace_queue(questions)
  clear_queue_marks()
  queue = questions
  for position, item in ipairs(queue) do
    mark_queued(item.context.buffer, item.context.line, position)
  end
end

-- splitting on %S+ already drops newlines, so the preview's virt_lines are safe
local function wrap_question(question, width)
  local lines = {}
  local line = ""
  for word in question:gmatch("%S+") do
    local candidate = line == "" and word or line .. " " .. word
    if line ~= "" and vim.fn.strdisplaywidth(candidate) > width then
      lines[#lines + 1] = line
      line = word
    else
      line = candidate
    end
  end
  lines[#lines + 1] = line ~= "" and line or "Type a question in the prompt above."
  return lines
end

local function create_panel(title, filetype, options)
  options = options or {}
  return Snacks.win({
    show = false,
    enter = false,
    title = title,
    footer = options.footer,
    footer_pos = options.footer_pos,
    border = options.border or "rounded",
    focusable = options.focusable,
    bo = vim.tbl_extend("force", {
      buftype = "nofile",
      bufhidden = "wipe",
      swapfile = false,
      filetype = filetype,
    }, options.buffer_options or {}),
    wo = vim.tbl_extend("force", {
      cursorline = true,
      wrap = false,
      signcolumn = "no",
    }, options.window_options or {}),
  })
end

local active_layout
local active_question_input
local last_question
local open_review

-- <leader>aQ (and config/nvim's q): bank a question about this spot to send with the others later.
-- Passing { voice = "<handy-binary>" } starts Handy recording on open; pressing q stops recording
-- and auto-queues once Handy pastes the transcription, <M-q> stops and opens review, and <Esc>
-- cancels Handy cleanly.
local function queue_question(options)
  if active_question_input and active_question_input:valid() then
    active_question_input:focus()
    vim.cmd("startinsert!")
    return
  end
  local voice_binary = options and options.voice or nil
  local question_context = context()
  local question_number = #queue + 1
  local question_input_width = 70
  local source_window = vim.api.nvim_get_current_win()
  local source_cursor = vim.api.nvim_win_get_cursor(source_window)
  local source_window_position = vim.fn.win_screenpos(source_window)
  local cursor_position = vim.fn.screenpos(source_window, source_cursor[1], source_cursor[2] + 1)
  local source_line = vim.api.nvim_get_current_line()
  local text_byte_column = source_line:find("%S") or 1
  local text_position = vim.fn.screenpos(source_window, source_cursor[1], text_byte_column)
  local question_input_row = cursor_position.row - source_window_position[1]
  local question_input_column = text_position.col - source_window_position[2]
  local function question_input_height(window)
    local wrapped_lines = math.ceil(vim.fn.strdisplaywidth(window:text()) / question_input_width)
    return math.min(math.max(wrapped_lines, 1), 6)
  end

  local voice_state = voice_binary and "recording" or nil
  local open_review_after_confirm = false
  local original_paste
  local question_input

  local function set_input_chrome(icon, prompt_text, footer_text, icon_highlight)
    if not (question_input and question_input:valid()) then
      return
    end
    local title = {
      { " " .. icon, icon_highlight or "SnacksInputIcon" },
      { " " .. prompt_text, "SnacksInputTitle" },
      { " ", "SnacksInputTitle" },
    }
    local footer = { { " " .. footer_text .. " ", "Comment" } }
    question_input.opts.title = title
    question_input.opts.footer = footer
    vim.api.nvim_win_set_config(question_input.win, { title = title, footer = footer })
  end

  local function remove_recording_q_map()
    if question_input and question_input.buf and vim.api.nvim_buf_is_valid(question_input.buf) then
      pcall(vim.keymap.del, "i", "q", { buffer = question_input.buf })
    end
  end

  local function restore_paste()
    if original_paste then
      vim.paste = original_paste
      original_paste = nil
    end
  end

  local function run_voice(flag)
    vim.system({ voice_binary, flag }, { text = true }, function(result)
      if result.code ~= 0 then
        vim.schedule(function()
          local reason = vim.trim(result.stderr or "")
          vim.notify(("handy %s failed%s"):format(flag, reason ~= "" and ": " .. reason or ""), vim.log.levels.ERROR)
          if voice_state == "recording" then
            voice_state = "idle"
            remove_recording_q_map()
            set_input_chrome(
              "?",
              ("Question %d"):format(question_number),
              question_context.display_file .. " · <CR> queue · <M-q> send"
            )
          end
        end)
      end
    end)
  end

  local function stop_recording()
    if voice_state ~= "recording" then
      return
    end
    voice_state = "transcribing"
    remove_recording_q_map()
    set_input_chrome(
      "?",
      ("Question %d · transcribing…"):format(question_number),
      question_context.display_file .. " · waiting for Handy (or type + <CR>)"
    )
    vim.cmd("startinsert!")
    run_voice("--toggle-transcription")
  end

  local function cancel_voice()
    if voice_state == "recording" or voice_state == "transcribing" then
      voice_state = "cancelled"
      remove_recording_q_map()
      restore_paste()
      run_voice("--cancel")
    end
  end

  local input_keys = {
    i_esc = {
      "<esc>",
      function(window)
        cancel_voice()
        window:execute("cancel")
      end,
      mode = "i",
      expr = false,
      desc = "Cancel and close prompt",
    },
    send = {
      "<M-q>",
      function(window)
        open_review_after_confirm = true
        if voice_state == "recording" then
          stop_recording()
          return
        end
        if voice_state == "transcribing" then
          if vim.trim(window:text()) == "" then
            return
          end
          voice_state = "idle"
        end
        window:execute("confirm")
      end,
      mode = { "i", "n" },
      desc = "Queue and open review",
    },
  }
  if voice_binary then
    input_keys.q = {
      "q",
      function(window)
        if voice_state == "recording" then
          stop_recording()
          return
        end
        cancel_voice()
        window:execute("cancel")
      end,
      mode = "n",
      desc = "Stop recording or cancel",
    }
    input_keys.i_cr = {
      "<cr>",
      function(window)
        if voice_state == "recording" and vim.trim(window:text()) == "" then
          stop_recording()
          return
        end
        if voice_state == "transcribing" and vim.trim(window:text()) ~= "" then
          voice_state = "idle"
        end
        window:execute("confirm")
      end,
      mode = { "i", "n" },
      expr = false,
      desc = "Stop recording or queue question",
    }
  end

  local initial_prompt = voice_binary and ("Question %d · recording"):format(question_number)
    or ("Question %d"):format(question_number)
  local initial_footer = voice_binary
      and (question_context.display_file .. " · q stop · <M-q> stop & send · Esc cancel")
    or (question_context.display_file .. " · <CR> queue · <M-q> send")

  question_input = Snacks.input({
    prompt = initial_prompt,
    default = voice_binary and nil or last_question,
    icon = voice_binary and "●" or "?",
    icon_pos = "title",
    expand = true,
    win = {
      relative = "win",
      win = source_window,
      width = question_input_width,
      max_width = question_input_width,
      height = question_input_height,
      max_height = 6,
      row = function(window)
        return question_input_row - question_input_height(window) - 3
      end,
      col = question_input_column,
      footer = { { " " .. initial_footer .. " ", "Comment" } },
      footer_pos = "center",
      wo = { wrap = true, linebreak = true },
      keys = input_keys,
      on_close = function(window)
        cancel_voice()
        restore_paste()
        if not voice_binary then
          local draft = vim.trim(window:text())
          last_question = draft ~= "" and draft or nil
        end
        if active_question_input == window then
          active_question_input = nil
        end
      end,
    },
  }, function(question)
    restore_paste()
    if active_question_input == question_input then
      active_question_input = nil
    end
    -- Neither branch clears the queue. Snacks.input passes nil on Esc and "" on an
    -- empty submit, and an earlier version read those as "empty means clear",
    -- which silently wiped a queue the operator had spent minutes building.
    if question ~= nil then
      question = flatten(question)
      if question ~= "" then
        last_question = nil
        queue[#queue + 1] = { question = question, context = question_context }
        mark_queued(question_context.buffer, question_context.line, #queue)
        if not open_review_after_confirm then
          vim.notify(("queued %d question%s"):format(#queue, #queue == 1 and "" or "s"))
        end
      end
    end
    if open_review_after_confirm then
      open_review()
    end
  end)

  if voice_binary then
    original_paste = vim.paste
    vim.paste = function(lines, phase)
      local result = original_paste(lines, phase)
      if
        question_input
        and question_input:valid()
        and vim.api.nvim_get_current_buf() == question_input.buf
        and (phase == -1 or phase == 3)
      then
        if voice_state == "transcribing" then
          voice_state = "idle"
          restore_paste()
          vim.schedule(function()
            if question_input and question_input:valid() then
              question_input:execute("confirm")
            end
          end)
        elseif voice_state == "recording" then
          -- Stopped via Handy's own hotkey instead of q: keep text in the prompt to review.
          voice_state = "idle"
          remove_recording_q_map()
          restore_paste()
          set_input_chrome(
            "?",
            ("Question %d"):format(question_number),
            question_context.display_file .. " · <CR> queue · <M-q> send"
          )
        end
      end
      return result
    end
    -- Typing manually while recording cancels Handy and switches to normal typing in the same box.
    -- InsertCharPre fires on keyboard input and never on bracketed paste.
    vim.api.nvim_create_autocmd("InsertCharPre", {
      buffer = question_input.buf,
      callback = function()
        if voice_state == "recording" then
          cancel_voice()
          voice_state = "idle"
          set_input_chrome(
            "?",
            ("Question %d"):format(question_number),
            question_context.display_file .. " · <CR> queue · <M-q> send"
          )
        end
      end,
    })
    vim.keymap.set("i", "q", stop_recording, {
      buffer = question_input.buf,
      nowait = true,
      desc = "Stop voice recording",
    })
    run_voice("--toggle-transcription")
  end

  active_question_input = question_input
end

-- <leader>aq (and config/nvim's <M-q>): review a subset of queued questions and send them to one live chat.
open_review = function()
  if #queue == 0 then
    return vim.notify("no queued questions", vim.log.levels.WARN)
  end

  local metadata = view_metadata()
  local first_context = queue[1].context
  local remote_context
  if first_context.remote_artifact then
    local fallback_owner = (metadata and metadata.remote_owner_host == first_context.remote_artifact.host)
        and metadata.remote_owner
      or nil
    remote_context = {
      host = first_context.remote_artifact.host,
      owner = first_context.remote_artifact.owner or fallback_owner,
    }
  elseif metadata and (metadata.remote_artifact_host or metadata.remote_owner_host) then
    remote_context = {
      host = metadata.remote_artifact_host or metadata.remote_owner_host,
      owner = metadata.remote_owner,
    }
  end

  local target_list = targets(remote_context)
  if #target_list == 0 then
    return vim.notify("no live agents", vim.log.levels.WARN)
  end
  if active_layout and active_layout:valid() then
    active_layout:close()
  end

  local selected_questions = {}
  for position = 1, #queue do
    selected_questions[position] = true
  end

  local question_index = 1
  local chat_index = default_chat_index(target_list, first_context, metadata)
  local chat_query = ""
  local filtered_chat_positions = {}
  for position = 1, #target_list do
    filtered_chat_positions[position] = position
  end
  local chat_matcher = require("snacks.picker.core.matcher").new({
    fuzzy = true,
    smartcase = false,
  })

  local view_namespace = vim.api.nvim_create_namespace("tx_ask_view")
  local help_text = " Tab change item · Space select · d delete · Enter send · q close"

  local function question_title()
    local selected_count = 0
    for position = 1, #queue do
      if selected_questions[position] then
        selected_count = selected_count + 1
      end
    end
    return (" [1] Questions %d/%d "):format(selected_count, #queue)
  end

  local function chat_title()
    return (" [2] Chats %d/%d "):format(chat_index, #target_list)
  end

  local function send_questions(target, selected_items)
    local questions = {}
    local sent_queue_positions = {}
    for index, item in ipairs(selected_items) do
      questions[index] = ("Q%d: %s | ctx: %s"):format(index, item.question, item.context.text)
      sent_queue_positions[item.queue_position] = true
    end
    local body = table.concat(questions, "  ||  "):gsub("\n", "\\n")
    local count = #questions
    send(target, via_label(selected_items[1].context, metadata), body, function()
      local remaining = {}
      for position, item in ipairs(queue) do
        if not sent_queue_positions[position] then
          remaining[#remaining + 1] = item
        end
      end
      replace_queue(remaining)
      vim.notify(("sent %d question%s to %s"):format(count, count == 1 and "" or "s", target.name))
    end)
  end

  local question_window = create_panel(question_title(), "markdown")
  local chat_filter_window = create_panel("", "regex", {
    border = "none",
    buffer_options = { buftype = "prompt" },
    window_options = { cursorline = false, winhighlight = "Normal:SnacksPickerInput" },
  })
  local chat_window = create_panel("", "markdown", { border = "none" })
  local preview_window = create_panel(" [3] Preview ", "", {
    footer = { { " " .. queue[1].context.display_file .. " ", "Comment" } },
    footer_pos = "center",
    window_options = { cursorline = false, number = true, relativenumber = false },
  })
  local help_window = create_panel("", "markdown", {
    border = "none",
    focusable = false,
    window_options = { cursorline = false, wrap = true, linebreak = true },
  })
  local chat_layout = {
    box = "vertical",
    height = 1 / 3,
    border = "rounded",
    title = chat_title(),
    { win = "chat_filter", height = 1 },
    { win = "chats" },
  }

  local layout
  layout = Snacks.layout.new({
    show = false,
    wins = {
      questions = question_window,
      chat_filter = chat_filter_window,
      chats = chat_window,
      preview = preview_window,
      help = help_window,
    },
    layout = {
      box = "vertical",
      width = 0.94,
      height = 0.84,
      border = "none",
      {
        box = "horizontal",
        {
          box = "vertical",
          width = 0.34,
          { win = "questions" },
          chat_layout,
        },
        { win = "preview" },
      },
      {
        win = "help",
        height = function()
          return vim.fn.strdisplaywidth(help_text) + 2 <= math.floor(vim.o.columns * 0.94) and 1 or 2
        end,
      },
    },
    on_close = function()
      if active_layout == layout then
        active_layout = nil
      end
    end,
  })
  active_layout = layout
  layout:show()
  local chat_box_window = layout.box_wins[chat_layout.id]

  local function set_lines(window, lines)
    vim.bo[window.buf].modifiable = true
    vim.api.nvim_buf_set_lines(window.buf, 0, -1, false, lines)
    vim.bo[window.buf].modifiable = false
  end

  local function set_title(window, title)
    window.opts.title = title
    vim.api.nvim_win_set_config(window.win, { title = title })
  end

  local function render_questions()
    set_title(question_window, question_title())
    local lines = {}
    local available_width = math.max(vim.api.nvim_win_get_width(question_window.win) - 5, 10)
    for position, item in ipairs(queue) do
      local question = truncate_text(item.question, available_width)
      lines[#lines + 1] = (" %s  %s"):format(selected_questions[position] and "●" or "○", question)
      lines[#lines + 1] = "      " .. item.context.display_file
      lines[#lines + 1] = ""
    end
    set_lines(question_window, lines)
    vim.api.nvim_buf_clear_namespace(question_window.buf, view_namespace, 0, -1)
    for position = 1, #queue do
      vim.api.nvim_buf_add_highlight(
        question_window.buf,
        view_namespace,
        selected_questions[position] and "DiagnosticOk" or "Comment",
        (position - 1) * 3,
        1,
        2
      )
      vim.api.nvim_buf_add_highlight(question_window.buf, view_namespace, "Comment", (position - 1) * 3 + 1, 0, -1)
    end
  end

  local function filter_chats()
    filtered_chat_positions = {}
    chat_matcher:init(chat_query)
    local matches = {}
    local selected_chat_is_visible = false
    for position, target in ipairs(target_list) do
      local searchable_text = target.name .. " " .. table.concat(target.tags, " ")
      local score = chat_matcher:match({ text = searchable_text, idx = position, score = 0 })
      if score > 0 then
        matches[#matches + 1] = { position = position, score = score }
        if position == chat_index then
          selected_chat_is_visible = true
        end
      end
    end
    table.sort(matches, function(left, right)
      if left.score == right.score then
        return left.position < right.position
      end
      return left.score > right.score
    end)
    for _, match in ipairs(matches) do
      filtered_chat_positions[#filtered_chat_positions + 1] = match.position
    end
    if not selected_chat_is_visible then
      chat_index = filtered_chat_positions[1] or 0
    end
  end

  local function render_chats()
    set_title(chat_box_window, chat_title())
    local lines = {}
    local selected_line
    for line, target_position in ipairs(filtered_chat_positions) do
      local target = target_list[target_position]
      lines[line] = (" %s %s"):format(target_position == chat_index and "➜" or " ", target.name)
      if target_position == chat_index then
        selected_line = line
      end
    end
    set_lines(chat_window, lines)

    vim.api.nvim_buf_clear_namespace(chat_window.buf, view_namespace, 0, -1)
    if selected_line then
      vim.api.nvim_buf_add_highlight(chat_window.buf, view_namespace, "DiagnosticInfo", selected_line - 1, 1, -1)
    end
    if selected_line then
      local view = vim.api.nvim_win_call(chat_window.win, vim.fn.winsaveview)
      local height = vim.api.nvim_win_get_height(chat_window.win)
      if selected_line < view.topline then
        view.topline = selected_line
      elseif selected_line > view.topline + height - 1 then
        view.topline = selected_line - height + 1
      end
      view.lnum = selected_line
      view.col = 0
      vim.api.nvim_win_call(chat_window.win, function()
        vim.fn.winrestview(view)
      end)
    end
  end

  local function refresh_chat_filter()
    local input = vim.api.nvim_buf_get_lines(chat_filter_window.buf, 0, 1, false)[1]
    local prompt = vim.fn.prompt_getprompt(chat_filter_window.buf)
    chat_query = input:sub(#prompt + 1)
    filter_chats()
    render_chats()
  end

  local function render_preview()
    local item = queue[question_index]
    local source_lines
    if vim.api.nvim_buf_is_valid(item.context.buffer) then
      source_lines = vim.api.nvim_buf_get_lines(item.context.buffer, 0, -1, false)
    elseif vim.fn.filereadable(item.context.file) == 1 then
      source_lines = vim.fn.readfile(item.context.file)
    else
      source_lines = { "Source is no longer available." }
    end

    preview_window.opts.footer = { { " " .. item.context.display_file .. " ", "Comment" } }
    preview_window:update()

    vim.bo[preview_window.buf].modifiable = true
    vim.api.nvim_buf_set_lines(preview_window.buf, 0, -1, false, source_lines)
    vim.bo[preview_window.buf].modifiable = false
    vim.bo[preview_window.buf].filetype = vim.filetype.match({ filename = item.context.file }) or ""
    vim.api.nvim_buf_clear_namespace(preview_window.buf, view_namespace, 0, -1)

    local available_width = math.max(vim.api.nvim_win_get_width(preview_window.win) - 6, 20)
    local virtual_lines = {}
    for position, line in ipairs(wrap_question(item.question, available_width)) do
      virtual_lines[position] = {
        { position == 1 and "  ? " or "    ", "DiagnosticVirtualTextHint" },
        { line .. " ", "DiagnosticVirtualTextHint" },
      }
    end

    local preview_line = math.min(math.max(item.context.line, 1), vim.api.nvim_buf_line_count(preview_window.buf))
    vim.api.nvim_buf_set_extmark(preview_window.buf, view_namespace, preview_line - 1, 0, {
      virt_lines = virtual_lines,
      virt_lines_above = true,
      line_hl_group = "CursorLine",
      priority = 200,
    })
    vim.api.nvim_win_set_cursor(preview_window.win, { preview_line, 0 })
    vim.api.nvim_win_call(preview_window.win, function()
      vim.cmd("normal! zt")
    end)
  end

  vim.fn.prompt_setprompt(chat_filter_window.buf, " Find: ")
  vim.api.nvim_create_autocmd({ "TextChangedI", "TextChanged" }, {
    buffer = chat_filter_window.buf,
    callback = refresh_chat_filter,
  })

  local function focus_chat()
    chat_filter_window:focus()
    vim.api.nvim_win_set_cursor(chat_filter_window.win, { 1, #chat_query })
    vim.cmd("startinsert!")
  end

  local function focus_questions()
    if vim.api.nvim_get_current_buf() == chat_filter_window.buf then
      refresh_chat_filter()
    end
    vim.cmd("stopinsert")
    question_window:focus()
  end

  local function focus_preview()
    if vim.api.nvim_get_current_buf() == chat_filter_window.buf then
      refresh_chat_filter()
    end
    vim.cmd("stopinsert")
    preview_window:focus()
  end

  local panel_windows = { question_window, chat_filter_window, chat_window, preview_window }
  local function map_all(keys, callback, description)
    for _, window in ipairs(panel_windows) do
      vim.keymap.set("n", keys, callback, { buffer = window.buf, nowait = true, desc = description })
    end
  end

  map_all("1", focus_questions, "Questions panel")
  map_all("2", focus_chat, "Chats panel")
  map_all("3", focus_preview, "Preview panel")
  vim.keymap.set("i", "1", focus_questions, { buffer = chat_filter_window.buf, desc = "Questions panel" })
  vim.keymap.set("i", "2", focus_chat, { buffer = chat_filter_window.buf, desc = "Chats panel" })
  vim.keymap.set("i", "3", focus_preview, { buffer = chat_filter_window.buf, desc = "Preview panel" })
  map_all("q", function()
    layout:close()
  end, "Close question review")
  map_all("<M-q>", function()
    layout:close()
  end, "Close question review")
  vim.keymap.set("i", "<M-q>", function()
    vim.cmd("stopinsert")
    layout:close()
  end, { buffer = chat_filter_window.buf, nowait = true, desc = "Close question review" })
  map_all("<Esc>", function()
    layout:close()
  end, "Close question review")

  local function move_question(direction)
    question_index = (question_index - 1 + direction) % #queue + 1
    vim.api.nvim_win_set_cursor(question_window.win, { (question_index - 1) * 3 + 1, 0 })
    render_preview()
  end
  local function delete_question()
    local remaining_questions = {}
    local remaining_selections = {}
    for position, item in ipairs(queue) do
      if position ~= question_index then
        remaining_questions[#remaining_questions + 1] = item
        remaining_selections[#remaining_questions] = selected_questions[position]
      end
    end
    replace_queue(remaining_questions)
    selected_questions = remaining_selections
    if #queue == 0 then
      layout:close()
      vim.notify("deleted last queued question")
      return
    end
    question_index = math.min(question_index, #queue)
    render_questions()
    render_preview()
    vim.api.nvim_win_set_cursor(question_window.win, { (question_index - 1) * 3 + 1, 0 })
    vim.notify(("deleted question; %d remaining"):format(#queue))
  end
  for _, window in ipairs({ question_window, preview_window }) do
    vim.keymap.set("n", "<Tab>", function()
      move_question(1)
    end, {
      buffer = window.buf,
      nowait = true,
      desc = "Next question",
    })
    vim.keymap.set("n", "<Down>", function()
      move_question(1)
    end, {
      buffer = window.buf,
      nowait = true,
      desc = "Next question",
    })
    vim.keymap.set("n", "<S-Tab>", function()
      move_question(-1)
    end, {
      buffer = window.buf,
      nowait = true,
      desc = "Previous question",
    })
    vim.keymap.set("n", "<Up>", function()
      move_question(-1)
    end, {
      buffer = window.buf,
      nowait = true,
      desc = "Previous question",
    })
    vim.keymap.set("n", "d", delete_question, {
      buffer = window.buf,
      nowait = true,
      desc = "Delete question",
    })
  end
  vim.keymap.set("n", "j", function()
    move_question(1)
  end, { buffer = question_window.buf, nowait = true })
  vim.keymap.set("n", "k", function()
    move_question(-1)
  end, { buffer = question_window.buf, nowait = true })
  vim.keymap.set("n", "<Space>", function()
    selected_questions[question_index] = not selected_questions[question_index]
    render_questions()
    render_preview()
  end, { buffer = question_window.buf, nowait = true, desc = "Toggle question" })

  local function move_chat(direction)
    if vim.api.nvim_get_current_buf() == chat_filter_window.buf then
      refresh_chat_filter()
    end
    if #filtered_chat_positions == 0 then
      return
    end
    local filtered_index = 1
    for position, target_position in ipairs(filtered_chat_positions) do
      if target_position == chat_index then
        filtered_index = position
      end
    end
    filtered_index = (filtered_index - 1 + direction) % #filtered_chat_positions + 1
    chat_index = filtered_chat_positions[filtered_index]
    render_chats()
  end
  for _, window in ipairs({ chat_filter_window, chat_window }) do
    vim.keymap.set("n", "<Tab>", function()
      move_chat(1)
    end, { buffer = window.buf, nowait = true, desc = "Next chat" })
    vim.keymap.set("n", "<Down>", function()
      move_chat(1)
    end, { buffer = window.buf, nowait = true, desc = "Next chat" })
    vim.keymap.set("n", "<S-Tab>", function()
      move_chat(-1)
    end, { buffer = window.buf, nowait = true, desc = "Previous chat" })
    vim.keymap.set("n", "<Up>", function()
      move_chat(-1)
    end, { buffer = window.buf, nowait = true, desc = "Previous chat" })
    vim.keymap.set("n", "j", function()
      move_chat(1)
    end, { buffer = window.buf, nowait = true })
    vim.keymap.set("n", "k", function()
      move_chat(-1)
    end, { buffer = window.buf, nowait = true })
    for _, key in ipairs({ "i", "/" }) do
      vim.keymap.set("n", key, function()
        focus_chat()
      end, { buffer = window.buf, nowait = true, desc = "Filter chats" })
    end
  end
  vim.keymap.set("i", "<Tab>", function()
    move_chat(1)
  end, { buffer = chat_filter_window.buf, nowait = true, desc = "Next chat" })
  vim.keymap.set("i", "<Down>", function()
    move_chat(1)
  end, { buffer = chat_filter_window.buf, nowait = true, desc = "Next chat" })
  vim.keymap.set("i", "<S-Tab>", function()
    move_chat(-1)
  end, { buffer = chat_filter_window.buf, nowait = true, desc = "Previous chat" })
  vim.keymap.set("i", "<Up>", function()
    move_chat(-1)
  end, { buffer = chat_filter_window.buf, nowait = true, desc = "Previous chat" })

  local function send_selected_questions()
    if vim.api.nvim_get_current_buf() == chat_filter_window.buf then
      refresh_chat_filter()
    end
    local selected_items = {}
    for position, item in ipairs(queue) do
      if selected_questions[position] then
        selected_items[#selected_items + 1] = {
          question = item.question,
          context = item.context,
          queue_position = position,
        }
      end
    end
    if #selected_items == 0 then
      return vim.notify("select at least one question", vim.log.levels.WARN)
    end
    if chat_index == 0 then
      return vim.notify("no chats match the filter", vim.log.levels.WARN)
    end

    local target = target_list[chat_index]
    vim.g.tx_ask_target = target.id
    layout:close()
    send_questions(target, selected_items)
  end
  vim.keymap.set("n", "<CR>", send_selected_questions, {
    buffer = question_window.buf,
    nowait = true,
    desc = "Send selected questions",
  })
  vim.keymap.set("n", "<CR>", send_selected_questions, {
    buffer = chat_window.buf,
    nowait = true,
    desc = "Send selected questions",
  })
  vim.keymap.set({ "n", "i" }, "<CR>", send_selected_questions, {
    buffer = chat_filter_window.buf,
    nowait = true,
    desc = "Send selected questions",
  })

  render_questions()
  render_chats()
  set_lines(help_window, { help_text })
  render_preview()
  question_window:focus()
  vim.api.nvim_win_set_cursor(question_window.win, { 1, 0 })
end

vim.keymap.set({ "n", "x" }, "<leader>aQ", queue_question, { desc = "Queue a question for the tx target" })
vim.keymap.set({ "n", "x" }, "<leader>aq", open_review, { desc = "Review and send queued tx questions" })

return {
  queue = queue_question,
  review = open_review,
}
