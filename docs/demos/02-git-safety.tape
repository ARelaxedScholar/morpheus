# Demo 2: Terminal-native Git safety (agent edit -> /diff -> /undo -> untouched HEAD/stash + morpheus verify)
# Render with: vhs docs/demos/02-git-safety.tape  (or: nix run nixpkgs#vhs -- docs/demos/02-git-safety.tape)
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

# Trigger a scoped agent edit (Morpheus snapshots a non-invasive pre-turn checkpoint automatically)
Type "Add a one-line comment at the top of README.md summarizing Morpheus"
Enter
Sleep 6s

# Inspect the colorized unified diff right inside the scrollable transcript
Type "/diff"
Enter
Sleep 2.5s

# List automatic per-turn checkpoints stored under refs/morpheus/checkpoints/* and revert cleanly
Type "/undo list"
Enter
Sleep 2s

Type "/undo"
Enter
Sleep 2s

# Prove HEAD and git stash are completely untouched using inline streaming shell
Type "!git status --short"
Enter
Sleep 1.5s

Type "!git stash list && git show-ref | grep morpheus/checkpoints | head -n 5"
Enter
Sleep 2.5s

Type "/quit"
Enter
Sleep 500ms

# Promote a deterministic verified Mark anchored in the SHA-256 hash-chained ledger
Type "morpheus verify cmd --task demo --claim 'clean workspace check' --artifact Cargo.toml -- git status --short"
Enter
Sleep 2.5s

Type "morpheus ledger verify"
Enter
Sleep 2s
