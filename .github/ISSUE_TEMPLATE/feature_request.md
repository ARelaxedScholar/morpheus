---
name: Feature request
about: Suggest a workflow improvement, harness adapter capability, or terminal UX upgrade
title: "[feat] "
labels: ["enhancement"]
assignees: ""
---

## Problem or Workflow Friction

Describe the concrete problem you hit when using Morpheus (or a capability a wrapped harness exposes that Morpheus does not yet match).

## Proposed Behavior

Describe the CLI flag, slash command, TUI interaction, harness adapter behavior, or editor integration you would like to see.

## Speed & Simplicity Check

Morpheus follows a strict single-process, zero-daemon, low-RSS speed doctrine.
- Does this require any background process, new network hop, or heavy dependency?
- Can it be expressed cleanly with terminal-native primitives (flags, `--json`, pipes, tmux/Neovim, declarative TOML)?

## Alternatives Considered

Any workarounds or alternative approaches you considered.
