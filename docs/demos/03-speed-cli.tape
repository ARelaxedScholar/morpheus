# Demo 3: Zero-Electron Rust footprint + scriptable --json UNIX primitive
# Run with: nix run nixpkgs#vhs -- docs/demos/03-speed-cli.tape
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

Type "# Single native Rust binary, zero Electron, zero daemon"
Enter
Sleep 600ms

Type "ls -lh $(which morpheus 2>/dev/null || echo target/release/morpheus)"
Enter
Sleep 1.5s

Type "morpheus status"
Enter
Sleep 2s

Type "morpheus capabilities --json | head -n 22"
Enter
Sleep 2.5s

Type "morpheus mcp list --json | head -n 20"
Enter
Sleep 2.5s

Type "morpheus ledger verify"
Enter
Sleep 2s
