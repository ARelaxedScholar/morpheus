# Demo 1: 1-second Absorption Receipt + Ctrl+P mid-thread hotswap (and 429 auto-failover) + /skills modal
# Render with: vhs docs/demos/01-hotswap.tape  (or: nix run nixpkgs#vhs -- docs/demos/01-hotswap.tape)
Output docs/assets/demo-hotswap.mp4
Output docs/assets/demo-hotswap.gif

Set Shell "bash"
Set FontFamily "JetBrains Mono"
Set FontSize 16
Set Width 1280
Set Height 760
Set Padding 20
Set Theme "TokyoNight"
Set TypingSpeed 45ms

Type "# 1-second Absorption Receipt, Ctrl+P hotswap (and 1-keystroke 429 failover), and /skills"
Enter
Sleep 600ms

Type "morpheus"
Enter
# Welcome screen shows the read-only 1-second Absorption Receipt (harnesses, rules, skills, MCP, sessions)
Sleep 2.5s

# Open cross-harness model picker and hotswap mid-thread (13 ms sealed SHA-256 handoff;
# the same sealed handoff backs 1-keystroke 429 / quota-wall auto-failover with [Enter])
Ctrl+P
Sleep 1.5s
Tab
Sleep 800ms
Type "codex"
Sleep 1s
Enter
Sleep 1.5s

# Open the interactive /skills fuzzy modal across every local harness root
Type "/skills"
Enter
Sleep 1.5s
Down
Sleep 800ms
Down
Sleep 1s
Escape
Sleep 800ms

# Inspect unified cross-harness MCP catalog & lazy-MCP savings
Type "/mcp"
Enter
Sleep 2s

# Browse foreign sessions across harnesses
Type "/resume"
Enter
Sleep 2s
Escape
Sleep 800ms

Type "/quit"
Enter
Sleep 500ms
