# portmirror

[![build status](https://img.shields.io/github/actions/workflow/status/romnn/portmirror/build.yaml?branch=main&label=build)](https://github.com/romnn/portmirror/actions/workflows/build.yaml)
[![test status](https://img.shields.io/github/actions/workflow/status/romnn/portmirror/test.yaml?branch=main&label=test)](https://github.com/romnn/portmirror/actions/workflows/test.yaml)
[![dependency status](https://deps.rs/repo/github/romnn/portmirror/status.svg)](https://deps.rs/repo/github/romnn/portmirror)

Forward every TCP port a remote Linux host listens on to the same port on your machine, over one
ssh connection, and keep the set in sync as services start and stop.

Because each port keeps its number, `http://app.localhost:8080` on your machine reaches port 8080 on
the remote with its `Host` header intact. A reverse proxy on the remote that routes by hostname,
such as `api.myapp.localhost`, keeps working without DNS changes, since browsers, curl and macOS
already resolve `*.localhost` to loopback.

## Install

Pick one:

```sh
# With Homebrew
brew install --cask romnn/tap/portmirror

# From source, which compiles it and takes a minute
cargo install --locked portmirror
```

## Usage

```sh
portmirror devbox.example.ts.net
portmirror -x 5432,6379 user@devbox    # skip some ports
```

```text
16:40:01 connected to devbox.example.ts.net, mirroring its listening ports
16:40:01 + 80 -> 127.0.0.1:80
16:40:01 + 5173 -> 127.0.0.1:5173
16:40:01 ! 3000: local port is in use, skipped until it frees up
16:42:17 - 5173
```

Press Ctrl-C to close every forward.

| Flag               | Default | Meaning                                       |
| ------------------ | ------- | --------------------------------------------- |
| `-x`, `--exclude`  |         | Comma-separated remote ports to skip          |
| `-i`, `--interval` | `2s`    | How often to rescan the remote's listen ports |

## How it works

- It starts one `ssh` ControlMaster connection with your system `ssh`, so `~/.ssh/config`, agents,
  jump hosts and Tailscale SSH all apply, and it can prompt for a password.
- Every interval it runs `ss -Htln` on the remote, then opens or closes a local listener per port.
  The master forwards each connection itself, so no new process starts and no new authentication
  happens.
- Listeners bind `127.0.0.1` and, unless IPv6 is turned off, `::1`, because macOS resolves
  `*.localhost` to `::1` first.
- Ports 80 and 443 listen on every interface, because macOS lets a normal user bind a port below
  1024 only there, and connections from other machines are closed unanswered. With the macOS
  firewall on, you may be asked once to allow `portmirror` incoming connections.
- Services bound only to the remote's loopback are reached too, since the relay connects from the
  remote side.
- A port that something on your machine already serves is skipped, with one warning, until it frees
  up.
- Privileged ports other than 80 and 443 are skipped, because they belong to system services such
  as sshd and the DNS stub resolver.

## Limitations

- The remote must be Linux with `ss` (iproute2) installed, and your machine Linux or macOS.
- If the remote proxy serves HTTPS with a locally generated certificate authority, your machine has
  to trust that authority too.

## License

MIT
