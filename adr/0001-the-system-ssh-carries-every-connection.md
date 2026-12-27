# 1. The system's ssh carries every connection

**Status:** accepted · **Date:** 2026-12-27

## Context

portmirror needs one authenticated connection to the remote and a forward for every port.
An ssh library, such as `russh`, offers both without another process.
It would not read all of `~/.ssh/config`, nor use agents, hardware keys, jump hosts and Tailscale SSH the way the user's own `ssh` does, and it would have to ask for passwords and host keys itself.

## Decision

- **One `ssh` ControlMaster holds the connection** and keeps the terminal, so it asks for whatever it needs.
- **Every other `ssh` runs through that master's control socket.**
  It reads no config and has `ProxyCommand=false`, so it fails instead of logging in on its own once the master is gone.
- **The master listens on a Unix socket for each port, and portmirror listens on the local port.**
  portmirror decides who may connect: macOS lets a normal user bind port 80 only on every interface, and other machines must not reach the remote's private services.

## Consequences

- The remote needs only `sshd` and `ss`.
- Windows is not supported, because its OpenSSH has no connection sharing.

## References

- `crates/portmirror/src/ssh.rs`, `crates/portmirror/src/local.rs`
