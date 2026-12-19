# Demo 3: Zero-Electron Rust footprint, 1-second morpheus absorb, and reproducible morpheus bench
# Render with: vhs docs/demos/03-speed-cli.tape  (or: nix run nixpkgs#vhs -- docs/demos/03-speed-cli.tape)
Output docs/assets/demo-speed-cli.mp4
Output docs/assets/demo-speed-cli.gif

Set Shell "bash"
Set FontFamily "JetBrains Mono"
Set FontSize 16
Set Width 1280
Set Height 760
Set Padding 20
Set Theme "TokyoNight"
Set TypingSpeed 40ms

Type "# Single native Rust binary: zero Electron, zero daemon"
Enter
Sleep 600ms

Type "ls -lh $(command -v morpheus 2>/dev/null || echo target/release/morpheus)"
Enter
Sleep 1.5s

# 1-second read-only Absorption Receipt (harnesses, rules, skills, MCP servers, sessions)
Type "morpheus absorb"
Enter
Sleep 2.5s

# Real local cold-start scoreboard + 98% lazy-MCP token savings + handoff latency
Type "morpheus bench --markdown --runs 3"
Enter
Sleep 4s

# Verify the SHA-256 hash-chained ledger
Type "morpheus ledger verify"
Enter
Sleep 2s
