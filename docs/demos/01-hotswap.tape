# Demo 1: Absorb existing setup + mid-conversation harness hotswap
# Run with: nix run nixpkgs#vhs -- docs/demos/01-hotswap.tape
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

Type "morpheus"
Enter
Sleep 2s

# Show absorbed MCP servers and skills from local harnesses
Type "/mcp"
Enter
Sleep 2.5s

Type "/skills"
Enter
Sleep 2.5s

# Open cross-harness model picker and hotswap mid-thread
Ctrl+P
Sleep 1.5s
Type "codex"
Sleep 1s
Enter
Sleep 1.5s

# Open foreign session browser
Type "/resume"
Enter
Sleep 2.5s
Escape
Sleep 1s

Type "/quit"
Enter
Sleep 500ms
