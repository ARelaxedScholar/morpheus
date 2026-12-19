# morpheus.nvim & Tmux Dotfiles

Minimal, zero-dependency Neovim and `tmux` integrations for [Morpheus](../../README.md).

## Neovim (`lazy.nvim`)

`morpheus.nvim` is a single ~95-line Lua plugin with **zero external Lua dependencies**. It keeps one persistent floating terminal buffer per Neovim session so toggling `:Morpheus` hides and reopens your live Morpheus control plane without losing context.

### Commands

| Command | Mode | Action |
|---|---|---|
| `:Morpheus [args]` | Normal | Toggle the floating Morpheus terminal (preserves session when hidden) |
| `:MorpheusSend [prompt]` | Normal / Visual | Send `@<relpath>:<line>` or `@<relpath>:<start>-<end>` (plus optional prompt) to Morpheus |
| `:MorpheusDiff [args]` | Normal | Open Morpheus and run `/diff` (e.g. `:MorpheusDiff staged`) |
| `:MorpheusUndo [args]` | Normal | Open Morpheus and run `/undo` (e.g. `:MorpheusUndo list`) |

### `lazy.nvim` Spec

```lua
{
  "ARelaxedScholar/morpheus",
  name = "morpheus.nvim",
  -- Load the plugin directory inside the Morpheus repo
  config = function(plugin)
    vim.opt.rtp:append(plugin.dir .. "/editors/morpheus.nvim")
    vim.cmd.runtime({ "plugin/morpheus.lua", bang = true })
  end,
  init = function()
    vim.g.morpheus = {
      cmd = "morpheus",
      width = 0.9,
      height = 0.9,
      border = "rounded",
    }
  end,
  cmd = { "Morpheus", "MorpheusSend", "MorpheusDiff", "MorpheusUndo" },
  keys = {
    { "<leader>am", "<cmd>Morpheus<cr>", desc = "Toggle Morpheus" },
    { "<leader>as", ":MorpheusSend<cr>", mode = { "n", "v" }, desc = "Send selection to Morpheus" },
    { "<leader>ad", "<cmd>MorpheusDiff<cr>", desc = "Morpheus git diff" },
    { "<leader>au", "<cmd>MorpheusUndo<cr>", desc = "Morpheus checkpoint undo" },
  },
}
```

Or from a local checkout:

```lua
{
  dir = "~/Documents/morpheus/editors/morpheus.nvim",
  cmd = { "Morpheus", "MorpheusSend", "MorpheusDiff", "MorpheusUndo" },
  keys = {
    { "<leader>am", "<cmd>Morpheus<cr>", desc = "Toggle Morpheus" },
    { "<leader>as", ":MorpheusSend<cr>", mode = { "n", "v" }, desc = "Send selection to Morpheus" },
  },
}
```

---

## Tmux Popup (1 Line)

Add this single line to `~/.tmux.conf` to open Morpheus in a 90% floating popup over any pane (`prefix + m`):

```tmux
bind-key m display-popup -E -w 90% -h 90% "morpheus"
```

To open Morpheus directly in the active pane's working directory:

```tmux
bind-key m display-popup -E -w 90% -h 90% -d "#{pane_current_path}" "morpheus"
```
