if vim.g.loaded_caor_nvim then
  return
end
vim.g.loaded_caor_nvim = 1

vim.api.nvim_create_user_command("CaorFinding", function(opts)
  require("caor").create_finding(opts)
end, { range = true, nargs = "+" })

vim.api.nvim_create_user_command("CaorSendFindings", function(opts)
  require("caor").send_findings(opts)
end, { nargs = "+" })
