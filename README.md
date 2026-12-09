# AI-Native OS Orchestrator

> A self-modifying, federated operating system where an AI agent continuously observes, plans, and optimizes the system — with human approval for every change.

## Overview

This is a Rust-based workspace implementing an AI-Native Operating System Orchestrator. The system learns from usage patterns, proposes optimizations, and implements them safely while keeping the human in control.

## Architecture

The orchestrator runs as a persistent agent that:

1. **Observes** system metrics (scheduler, memory, network, block) via eBPF
2. **Plans** optimizations using a local LLM (Qwen2.5-Coder-32B) + RAG
3. **Proposes** changes with risk assessment, test plans, and rollback strategies
4. **Waits for approval** via TUI or Web UI
5. **Executes** in isolated Firecracker microVMs
6. **Validates** statistically before promoting
7. **Federates** knowledge across devices via Tailscale + Automerge + Git

## Crates (Workspace Members)

| Crate | Responsibility |
|-------|----------------|
| `orchestrator-core` | Main loop, state machine, lazy component loading |
| `orchestrator-observe` | eBPF collectors (scheduler, network, block, memory) |
| `orchestrator-plan` | LLM + RAG planner (candle/llama.cpp, Qdrant) |
| `orchestrator-act` | Nix builder, Firecracker/QEMU sandbox, kexec |
| `orchestrator-validate` | Statistical validation (t-test, bootstrap CI) |
| `orchestrator-federate` | Tailscale mesh, Automerge CRDT, Git sync |
| `orchestrator-ui` | TUI (ratatui) + Web (axum/HTMX) |
| `orchestrator-policy` | OPA/Rego policy engine |
| `orchestrator-common` | Shared types, errors, config, events, state |

## Prerequisites

- NixOS 24.05+ with flakes enabled
- Hardware with virtualization support (KVM)
- 16GB+ RAM for 32B model (8GB for 7B model)
- GPU/NPU for accelerated inference (optional but recommended)

## Quick Start

```bash
# Enter dev shell
nix develop

# Build
cargo build --release --workspace

# Deploy to NixOS
sudo nixos-rebuild switch --flake .#$(hostname)
```

## Configuration

1. Set your Tailscale auth key:
   ```bash
   export TAILSCALE_AUTH_KEY="tskey-xxx"
   ```

2. Configure model path in `/etc/orchestrator/config.toml`

3. Start the orchestrator:
   ```bash
   sudo systemctl start orchestrator
   ```

4. Access Web UI: http://localhost:8080

## License

Apache-2.0