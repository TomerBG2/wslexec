# wslexec

`wslexec` is a specialized tool for WSL2 that allows you to execute commands within the **WSL2 Root PID Namespace** while maintaining your current distribution's **Mount Namespace**.

## Why is this needed?

In WSL2, each distribution runs in its own PID namespace, isolated from the global init process and other containers. 


`wslexec` solves this by:
1. Running a **server** in the Root PID Namespace.
2. Accepting commands from a **client** in your Distro.
3. Spawning the command in the Root PID NS, but **entering back** into your Distro's Mount NS.
4. Correctly remounting `/proc` so tools see global processes, not just the distro's containerized ones.

## Architecture

*   **wslexec_server**: A binary that must be executed as root in the Root PID Namespace. It listens on a shared Unix socket at `/mnt/wsl/wslexec.sock`.
*   **wslexec**: The client CLI tool. It connects to the server, mimics the current environment (Variables, CWD), and proxies I/O (stdin/stdout/stderr) and signals.

## Installation

Pre-built static binaries for `x86_64` and `aarch64` Linux are published on every version tag at the [Releases page](https://github.com/ofek-sha/wslexec/releases). Both binaries are statically linked against musl, so they run on any WSL2 distribution.

```bash
VERSION=v0.1.0
TARGET=x86_64-linux-musl   # on ARM64 Windows / Snapdragon hosts: aarch64-linux-musl
REPO=ofek-sha/wslexec
ARCHIVE="wslexec-${VERSION}-${TARGET}.tar.gz"

curl -fsSL -o "$ARCHIVE" \
  "https://github.com/${REPO}/releases/download/${VERSION}/${ARCHIVE}"
curl -fsSL -o SHA256SUMS \
  "https://github.com/${REPO}/releases/download/${VERSION}/SHA256SUMS"

sha256sum --check --ignore-missing SHA256SUMS
tar -xzf "$ARCHIVE"

sudo install -m 0755 wslexec        /usr/local/bin/wslexec
sudo install -m 0755 wslexec_server /usr/local/bin/wslexec_server
```

See **Usage** below for how to run `wslexec_server` from the Root PID namespace shell. Depending on how you invoke the debug shell, the server binary may need to be placed at a path the Root PID namespace can reach.

## Usage

For the server run it under:
```bash
wsl --debug-shell
```

Then simply prefix your command with `wslexec`:

```bash
# Run a shell in Root PID NS
wslexec ps aux

```

## Features

*   **Namespace Hybridization**: Root PID NS + Distro Mount NS.
*   **Transparent I/O**: stdin, stdout, and stderr are streamed.
*   **Signal Propagation**: Ctrl+C and other signals are forwarded to the remote process.
*   **Environment Preservation**: Current working directory and environment variables are preserved.
