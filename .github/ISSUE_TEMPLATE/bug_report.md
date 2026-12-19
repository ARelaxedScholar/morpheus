---
name: Bug report
about: Report a bug in Morpheus (run /bug inside Morpheus first for a redacted diagnostic report)
title: "[bug] "
labels: ["bug"]
assignees: ""
---

## Recommended First Step: Run `/bug` Inside Morpheus

If Morpheus can launch, run **`/bug <short description>`** (or `/git_issue <short description>`) directly inside the TUI.

Morpheus automatically builds a bounded, locally redacted diagnostic snapshot (version, OS, role, harness, model, execution phase, worker lifecycle, error class, timings) while **excluding** conversation contents, source code, raw tool arguments, secrets, environment variables, and personal filesystem paths.

- Press **`w`** in the review pane to export the redacted Markdown offline and paste it below.
- Or press **`Ctrl+S`** then **`y`** to review and submit directly to GitHub.

---

## Summary

A clear, concise description of what went wrong.

## Redacted `/bug` Export or `morpheus doctor --json` Output

```text
Paste your exported `/bug` report (or `morpheus doctor --json` output if Morpheus cannot launch) here.
```

## Steps to Reproduce

1. Run `...`
2. Press / enter `...`
3. Observe `...`

## Expected vs. Actual Behavior

- **Expected:**
- **Actual:**

## Environment (if `/bug` could not run)

- **Morpheus version (`morpheus --version`):**
- **OS & architecture (`uname -a`):**
- **Terminal / multiplexer (e.g., Ghostty, Kitty, Alacritty, tmux, SSH, Neovim `:terminal`):**
- **Active harness & model (if applicable):**
