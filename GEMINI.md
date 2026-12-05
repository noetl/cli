# NoETL CLI Project Instructions (Gemini CLI)

## Automation Commands

**Always use the `noetl` binary** (or `ntl` alias) for running automation tasks.

### Common Commands

```bash
# Execute a playbook locally
noetl run <playbook_path> [--set key=value]

# Pass variables
noetl run playbook.yaml --set env=prod --set version=v2.5.5

# Server / worker: the Rust binaries `noetl-control-plane` and `noetl-worker`
# (not started by this CLI; `noetl server start` / `noetl worker start` were
# removed). Deploy them with noetl/ops: kind -> automation/development/noetl.yaml
# (kind only); GKE -> ci/manifests/noetl/*-prod.yaml (see automation/gcp_gke/README.md).
# The old `noetl k8s` commands are deprecated and hidden; do not use them.
# `stop` only cleans up processes left by the old Python server/worker:
noetl server stop [--force]
noetl worker stop [--name <name>] [--force]

# Database operations
noetl db init
noetl db validate

# Build Docker images
noetl build [--no-cache]

# Context management
noetl context add <name> --server-url <url> [--set-current]
noetl context list
noetl context use <name>
noetl context current

# Auth management
noetl auth login --browser-pkce
noetl auth logout

# Gateway mode
noetl --gateway catalog list Playbook
noetl --gateway exec <playbook_id>

# SQL queries
noetl query "SELECT * FROM noetl.keychain LIMIT 5"
```

### Installation

```bash
# Via Cargo
cargo install --bins noetl

# Via Homebrew
brew tap noetl/tap
brew install noetl
```

## Project Structure

- `src/` - Rust source code
- `Cargo.toml` - Crate configuration and dependencies
- `Dockerfile` - Container build definition
- `README.md` - Usage documentation and release channels
- `.github/` - Release workflows and CI
