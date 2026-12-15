# Demo 2: Terminal-native Git safety (/diff, /undo without touching HEAD or stash)
# Run with: nix run nixpkgs#vhs -- docs/demos/02-git-safety.tape
Output docs/assets/demo-git-safety.mp4
Output docs/assets/demo-git-safety.gif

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

# Inspect current diff right inside the scrollable transcript
Type "/diff"
Enter
Sleep 2.5s

# List automatic per-turn checkpoints stored under refs/morpheus/checkpoints/*
Type "/undo list"
Enter
Sleep 2.5s

# Prove HEAD and git stash are untouched using inline streaming shell
Type "!git stash list && git show-ref | grep morpheus/checkpoints | head -n 5"
Enter
Sleep 3s

Type "/quit"
Enter
Sleep 500ms
