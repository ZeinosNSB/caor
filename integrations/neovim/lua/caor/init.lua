-- Thin Neovim -> CAOR bridge for submitting structured review findings
-- directly through CAOR Operator IPC (`caor operator finding.create`).
-- Never injects prompts into agent terminals or bypasses review gates.

local M = {}

M.config = {
  caor_bin = "caor",
  state_dir = nil,
}

function M.setup(opts)
  M.config = vim.tbl_deep_extend("force", M.config, opts or {})
end

local function realpath(p)
  local uv = vim.uv or vim.loop
  if uv and uv.fs_realpath then
    return uv.fs_realpath(p) or vim.fn.resolve(p)
  end
  return vim.fn.resolve(p)
end

local function safe_system(argv, opts)
  local ok, handle = pcall(vim.system, argv, opts)
  if not ok or not handle then
    return nil, tostring(handle)
  end
  return handle:wait(), nil
end

local function git_stdout(args, cwd)
  local res = safe_system(vim.list_extend({ "git" }, args), { cwd = cwd, text = true })
  if not res or res.code ~= 0 then return nil end
  return (res.stdout or ""):gsub("%s+$", "")
end

local function current_location(line1, line2)
  local raw_buf = vim.api.nvim_buf_get_name(0)
  if raw_buf == "" then return nil, "buffer has no file path" end
  local buf = realpath(raw_buf)
  local dir = vim.fn.fnamemodify(buf, ":h")
  local raw_root = git_stdout({ "rev-parse", "--show-toplevel" }, dir)
  if not raw_root or raw_root == "" then return nil, "file is not inside a git worktree" end
  local root = realpath(raw_root)
  if not vim.startswith(buf, root .. "/") then
    return nil, "buffer path is outside the git worktree root"
  end
  local oid = git_stdout({ "rev-parse", "HEAD" }, dir)
  if not oid or oid == "" then return nil, "cannot resolve HEAD commit OID" end
  local rel = buf:sub(#root + 2)
  local l1 = line1 or vim.api.nvim_win_get_cursor(0)[1]
  local l2 = line2 or l1
  if l2 < l1 then l1, l2 = l2, l1 end
  return { file_path = rel, line_start = l1, line_end = l2, candidate_oid = oid }, nil
end

local function call_caor(op, payload)
  local argv = { M.config.caor_bin, "operator", op, vim.json.encode(payload) }
  if M.config.state_dir then
    table.insert(argv, M.config.state_dir)
  end
  local res, err = safe_system(argv, { text = true })
  if not res then
    vim.notify("CAOR " .. op .. " could not execute `" .. M.config.caor_bin .. "`: " .. tostring(err), vim.log.levels.ERROR)
    return nil
  end
  local ok, decoded = pcall(vim.json.decode, res.stdout or "")
  if res.code ~= 0 or not ok or type(decoded) ~= "table" or not decoded.ok then
    local detail = (ok and type(decoded) == "table" and decoded.error and decoded.error.message)
      or res.stderr or res.stdout or "unknown error"
    vim.notify("CAOR " .. op .. " failed: " .. tostring(detail), vim.log.levels.ERROR)
    return nil
  end
  return decoded
end

--- Submit a structured finding for the current line or visual selection.
--- Usage: :[range]CaorFinding <task_id> <attempt_id> <task_rev> <blocking|should_fix|note> <description>
function M.create_finding(opts)
  local loc, err = current_location(opts.line1, opts.line2)
  if not loc then
    vim.notify("CAOR: " .. err, vim.log.levels.WARN)
    return
  end
  local task_id, attempt_id, task_rev, severity, desc =
    (opts.args or ""):match("^(%d+)%s+(%d+)%s+(%d+)%s+(%S+)%s+(.+)$")
  if not desc then
    vim.notify(
      "Usage: :[range]CaorFinding <task_id> <attempt_id> <task_rev> <blocking|should_fix|note> <description>",
      vim.log.levels.INFO
    )
    return
  end
  local reply = call_caor("finding.create", {
    task_id = tonumber(task_id),
    attempt_id = tonumber(attempt_id),
    task_rev = tonumber(task_rev),
    candidate_oid = loc.candidate_oid,
    file_path = loc.file_path,
    line_start = loc.line_start,
    line_end = loc.line_end,
    severity = severity,
    description = desc,
  })
  if reply then
    vim.notify(
      string.format("CAOR: recorded finding #%s at %s:%d", tostring(reply.result.finding_id), loc.file_path, loc.line_start),
      vim.log.levels.INFO
    )
  end
end

function M.send_findings(opts)
  local attempt_id, csv = (opts.args or ""):match("^(%d+)%s+([%d,]+)$")
  if not csv then
    vim.notify("Usage: :CaorSendFindings <attempt_id> <id1,id2,...>", vim.log.levels.INFO)
    return
  end
  local ids = {}
  for id in csv:gmatch("%d+") do
    table.insert(ids, tonumber(id))
  end
  local reply = call_caor("finding.send_to_agent", {
    attempt_id = tonumber(attempt_id),
    finding_ids = ids,
  })
  if reply then
    vim.notify("CAOR: dispatched " .. tostring(reply.result.dispatched) .. " finding(s) to agent inbox", vim.log.levels.INFO)
  end
end

return M
