-- morpheus.nvim: minimal, zero-dependency Neovim floating terminal bridge for Morpheus.
if vim.g.loaded_morpheus_nvim then return end
vim.g.loaded_morpheus_nvim = 1

local state = { buf = nil, win = nil, job_id = nil }

local function cfg()
  return vim.tbl_extend("force", { cmd = "morpheus", width = 0.9, height = 0.9, border = "rounded" }, vim.g.morpheus or {})
end

local function is_alive()
  return state.job_id and state.buf and vim.api.nvim_buf_is_valid(state.buf) and vim.fn.jobwait({ state.job_id }, 0)[1] == -1
end

local function open_window()
  local o = cfg()
  local w = math.max(40, math.floor(vim.o.columns * o.width))
  local h = math.max(12, math.floor((vim.o.lines - vim.o.cmdheight) * o.height))
  state.win = vim.api.nvim_open_win(state.buf, true, {
    relative = "editor",
    width = w,
    height = h,
    row = math.floor((vim.o.lines - h) / 2),
    col = math.floor((vim.o.columns - w) / 2),
    style = "minimal",
    border = o.border,
    title = " Morpheus ",
    title_pos = "center",
  })
end

local function ensure_open(extra_args)
  if state.win and vim.api.nvim_win_is_valid(state.win) and is_alive() then
    vim.api.nvim_set_current_win(state.win)
    return false
  end
  if is_alive() then
    open_window()
    return false
  end
  local bin = cfg().cmd
  if vim.fn.executable(bin) ~= 1 then
    vim.notify("morpheus.nvim: '" .. bin .. "' not found on PATH", vim.log.levels.ERROR)
    return nil
  end
  state.buf = vim.api.nvim_create_buf(false, true)
  vim.bo[state.buf].bufhidden = "hide"
  open_window()
  local cmd = extra_args and extra_args ~= "" and (bin .. " " .. extra_args) or bin
  state.job_id = vim.fn.termopen(cmd, {
    on_exit = function()
      state.job_id = nil
      if state.win and vim.api.nvim_win_is_valid(state.win) then vim.api.nvim_win_close(state.win, true) end
      state.win = nil
    end,
  })
  return true
end

local function send(text)
  local just_started = ensure_open()
  if just_started == nil then return end
  local function dispatch()
    if state.job_id then vim.api.nvim_chan_send(state.job_id, text) end
  end
  if just_started then vim.defer_fn(dispatch, 150) else dispatch() end
  vim.cmd("startinsert")
end

vim.api.nvim_create_user_command("Morpheus", function(opts)
  if state.win and vim.api.nvim_win_is_valid(state.win) and opts.args == "" then
    vim.api.nvim_win_close(state.win, true)
    state.win = nil
    return
  end
  if ensure_open(opts.args) ~= nil then vim.cmd("startinsert") end
end, { nargs = "*", desc = "Toggle Morpheus floating terminal" })

vim.api.nvim_create_user_command("MorpheusSend", function(opts)
  local path = vim.api.nvim_buf_get_name(0)
  local rel = path ~= "" and vim.fn.fnamemodify(path, ":.") or "[No Name]"
  local l1 = opts.range > 0 and opts.line1 or vim.api.nvim_win_get_cursor(0)[1]
  local l2 = opts.range > 0 and opts.line2 or l1
  local ref = l1 == l2 and string.format("@%s:%d", rel, l1) or string.format("@%s:%d-%d", rel, l1, l2)
  send(opts.args ~= "" and (ref .. " " .. opts.args .. "\r") or (ref .. " "))
end, { range = true, nargs = "*", desc = "Send current file/line range to Morpheus" })

vim.api.nvim_create_user_command("MorpheusDiff", function(opts)
  send((opts.args ~= "" and ("/diff " .. opts.args) or "/diff") .. "\r")
end, { nargs = "*", desc = "Show Morpheus colorized git diff" })

vim.api.nvim_create_user_command("MorpheusUndo", function(opts)
  send((opts.args ~= "" and ("/undo " .. opts.args) or "/undo") .. "\r")
end, { nargs = "*", desc = "Run Morpheus reversible git checkpoint undo" })
