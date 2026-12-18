# atk — Admin Toolkit

By [or1k.net](https://or1k.net)

![atk home menu](docs/homemenu-demo.gif)

A single Rust + [ratatui](https://ratatui.rs) TUI binary that bundles eleven
sysadmin tools:

| Module | What it does |
|---|---|
| **SSH Server Manager** | Browse/add/edit/delete hosts straight from `~/.ssh/config` (comments and untouched blocks preserved byte-for-byte), tag servers and browse them by tag like folders, connect in a window inside atk (with scp/rsync file transfers) or hand the terminal to `ssh`, pin favorites, ping, copy the resolved `ssh` command, background port forwarding |
| **SSH User Manager** | Create/remove Linux users + `authorized_keys` on remote hosts, manage reusable SSH key "profiles" |
| **Cloudflare DNS Manager** | Manage DNS records across multiple Cloudflare accounts via a scoped API Token — real per-record IDs (Update is a genuine `PUT`, not delete-then-recreate), a Proxied toggle for A/AAAA/CNAME |
| **GoDaddy DNS Manager** | Manage DNS records across multiple GoDaddy API accounts |
| **MySQL User Manager** | Create/list/delete MySQL/MariaDB users, rotate passwords, grant privileges, create databases (charset/collation) — direct or via an SSH jump host |
| **PostgreSQL User Manager** | Create/list/delete PostgreSQL roles, rotate passwords, grant database privileges, create databases (owner/encoding) — direct or via an SSH jump host |
| **ClickHouse User Manager** | Create/list/edit/delete ClickHouse users (password, profile, allowed IPs), create databases (engine, `ON CLUSTER`) — direct SQL over HTTP (optionally via an SSH tunnel) or the legacy SSH + `users.d/*.xml` route |
| **Logs & Journals Reader** | SSH in and read the systemd journal (`journalctl`) or a plain file under `/var/log` (browsable), with severity filtering (warning/error/crit/...), text search, and optional auto-refresh |
| **Kernel Tuner** | Best-practice sysctl/sysfs/ulimit tuning (134 curated tunables, each with a plain-English why) for desktop, database, traffic, gaming, AI/compute, container/Kubernetes, low-latency, laptop, storage, or security-hardening workloads — local or remote over SSH, runtime-only unless you opt into persisting |
| **SSL Certificate Manager** | Detects what's actually serving TLS on `:443` (web server + version, every vhost's domains) straight from the live nginx/apache config, shows each cert's expiry, and swaps in a new cert — and, separately, a new CA/chain file — with a config test before reload and automatic rollback if it fails |
| **Config Syntax Checker** | Validates JSON/TOML/YAML/XML files, local or over SSH, with a full-size scrollable error view instead of a one-line summary — and an optional best-effort auto-fix for common mechanical mistakes, gated behind an explicit confirmation and a backup |

The MySQL, PostgreSQL and ClickHouse managers all save reusable **connection
profiles** (label, host, port, DB user, encrypted password, optional SSH
tunnel settings) so credentials are only entered once — pick a saved
connection from a dropdown instead of retyping it every time. ClickHouse
connections additionally pick a **mode**: direct `SQL` (ClickHouse's HTTP
interface) or legacy `SSH (XML)` (hand-edits `/etc/clickhouse-server/users.d/*.xml`
over SSH, for deployments that provision users that way).

Run `atk` with no arguments to get a home menu — pick a tool, use it,
`Esc` goes back to the menu, `Ctrl+C` quits from anywhere. The menu order
is customizable: `Shift+K`/`Shift+J` on a tool moves it up/down, saved immediately to
`menu_order.json` (e.g. move a DB manager into slot 1 if that's what you
reach for first).

## Install

A prebuilt binary for Linux x86_64 / aarch64 is attached to every
[release](https://github.com/0r1k/admintoolkit/releases) (OpenSSL compiled
in, nothing else to install). The link always points at the latest one:

```bash
mkdir -p ~/.local/bin
curl -fLo ~/.local/bin/atk https://github.com/0r1k/admintoolkit/releases/latest/download/atk-linux-$(uname -m)
chmod +x ~/.local/bin/atk
atk
```

## Update

```bash
atk update
```

Checks the latest GitHub release, shows what's new and asks `[Y/n]`; the
binary is replaced in place (wherever `atk` is installed) after its SHA-256
checksum is verified. If it lives somewhere you can't write to (e.g.
`/usr/local/bin`), run `sudo atk update`.

- `atk update -y` — don't ask
- `atk update --force` — reinstall even if the latest version is installed
- `atk check-updates` — only check
- `atk --version` — the installed version

On every launch the home menu checks for a new release in the background
(silently skipped when offline). If there is one, the banner shows
`Update available` — press `u` to close atk and run the update in the same
terminal. `ATK_NO_UPDATE_CHECK=1` turns the check off.

A binary built from source (`./target/release/atk`) is not self-updated —
use `git pull && make release` for it.

## Build from source

```bash
cargo build --release      # needs OpenSSL headers: openssl-devel / libssl-dev
./target/release/atk
make install               # copies it to ~/.local/bin/atk
```

## Config

Every module that needs to persist something shares one config directory
(the SSL Certificate Manager doesn't — it has no saved state of its own,
only the live server config it reads each time):

```text
Linux:   ~/.config/admintoolkit/
macOS:   ~/Library/Application Support/admintoolkit/
Windows: %AppData%/admintoolkit/
```

but each keeps its own file inside it, so the tools stay independent:

```text
admintoolkit/
├── easyssh.json        SSH Server Manager: tags/pin/last-seen/SSH-count metadata (servers themselves live in ~/.ssh/config)
├── menu_order.json     Home menu: your custom tool order, if you've moved anything with K/J
├── theme.json          Your chosen color theme (F9/Shift+F9 to cycle)
├── ssh_users.json     SSH User Manager: profiles + default SSH settings
├── clickhouse.json    ClickHouse Manager: connection profiles (mode, host/port/user or SSH target, encrypted passwords)
├── godaddy.json        GoDaddy Manager: accounts (label, API key, encrypted secret)
├── cloudflare.json     Cloudflare Manager: accounts (label, encrypted API Token)
├── mysql.json          MySQL Manager: connection profiles (host/port/user, encrypted DB + SSH passwords)
├── postgresql.json     PostgreSQL Manager: same, for Postgres
├── logs.json            Logs & Journals Reader: connection profiles (host/SSH user/key, encrypted SSH password)
├── kerneltune_history.json  Kernel Tuner: per-target history of applied/persisted changes, for Revert
└── .godaddy.key         random AES-256 key used to encrypt every secret above at rest
```

Files are created automatically on first use. `.godaddy.key` is written with
`0600` permissions on Unix.

### About secret storage

There's no cross-platform equivalent of an OS-backed keychain (Keychain on
macOS, DPAPI on Windows, libsecret/kwallet on Linux) without pulling in a
native keyring dependency (which needs libsecret/dbus dev headers to build
on Linux), so `atk` instead encrypts every secret it stores — GoDaddy API
secrets, and MySQL/PostgreSQL/SSH passwords for the DB managers — with
AES-256-GCM under a random key stored next to the data
(`.godaddy.key`, owner-only permissions; the name predates it covering more
than GoDaddy). This protects secrets from casual disk/backup browsing, but
— unlike an OS keychain — the key lives on the same disk as the ciphertext,
so it isn't a defense against another process running as the same user.
Don't sync `~/.config/admintoolkit/` to a shared or less-trusted machine
without both files.

### SSH Server Manager: `~/.ssh/config` as the source of truth

Servers aren't stored in atk's own config at all — they *are* whatever
`Host` blocks are in `~/.ssh/config`, the same file `ssh` itself reads.
Editing a server through the TUI writes straight back to that file; blocks
you haven't touched (including comments and a global `Host *` block, say)
round-trip byte-for-byte, and every write goes through an atomic
temp-file-plus-rename plus two kinds of backup: a one-time
`config.original.backup` next to the file (created before atk's very first
edit, never overwritten again) and a rolling `config-<timestamp>-easyssh.backup`
on every subsequent save (newest 10 kept, older ones pruned automatically).

Tags/pin/last-seen/SSH-count aren't SSH concepts, so they live separately
in `easyssh.json` instead of being smuggled into the config file as
comments. Tags double as **groups**: the Tags tab (`F2`) lists every tag
with a count, and opening one filters the server list down to just that
tag — a lightweight "folder" view for grouping servers by role (`VPS`,
`DB`, ...) or environment without touching the underlying SSH config.

Only the dozen or so fields people actually set by hand (Host/User/Port,
identity files, `ProxyJump`, `LocalForward`, `ForwardAgent`, ...) get their
own form field; every other `ssh_config` directive (ciphers, `ProxyCommand`,
`ControlMaster`, canonicalization, ...) round-trips through a single
semicolon-separated **Advanced** field (`Key: Value; Key2: Value2`) instead
of a dedicated widget each — nothing is lost, it just isn't all
individually labeled.

#### Connecting: Native or Direct

Picking a server asks how to connect:

- **Native ATK SSH Connect** opens the session as a terminal window inside
  atk, on the **Sessions** tab (`F3`). The rest of atk stays available: the
  session keeps running while you use other tools, and several can be open
  at once. Below the terminal is a two-pane file browser (local | server)
  that copies files and directories either way with `scp` or `rsync`, in the
  background. Transfers share the session's already-authenticated connection
  (OpenSSH `ControlMaster`), so they never ask for a password or 2FA code
  again. `rsync` has to be installed on both ends.
- **Direct SSH Connect** suspends atk and hands the whole terminal to `ssh`,
  returning to the server list when you log out.

Both run the real `ssh` binary against your `~/.ssh/config`. Password,
passphrase and host-key prompts appear in the terminal as usual.

![SSH Server Manager demo](docs/easyssh-demo.gif)

### SSH User Manager

Saved SSH key **profiles** (a name + a public key) get provisioned onto one
or more remote hosts at once — a comma-separated server list, or one built
up by mixing pasted IPs with picks from the same host picker every other
screen uses. Add and Remove each run as one batched SSH session per host,
reporting per-host success/failure rather than stopping at the first
failure. The same logic backs both the TUI and the
[scriptable CLI](#cli-scriptable-non-interactive) below.

![SSH User Manager demo](docs/sshuser-demo.gif)

### One host, entered once

Every screen with an SSH-related field (SSH User Manager's Servers list;
MySQL/PostgreSQL/ClickHouse's SSH tunnel host; Logs & Journals' target host)
can pull from hosts already saved in the SSH Server Manager instead of
retyping them: press `Enter` (or click) on the field and a filterable
picker lists every `Host` block from `~/.ssh/config`, prefilling
Host/Port/User/identity file from whichever one you pick. A block with no
explicit `HostName` (just `Host 10.0.0.5` on its own, say) resolves to the
alias itself as the target, the same way `ssh` treats it. In the SSH User
Manager, since Servers is a bulk comma-separated list, picking a host
*appends* it instead of replacing the field, so you can build up a
multi-server list by mixing picks and pasted IPs.

This only ever fills the SSH side — database-specific fields (DB user,
password, port) aren't part of an SSH host and are always left for you to
fill in, since a tunnel's jump host isn't the database itself.

Connection pickers that show a dropdown (MySQL/PostgreSQL/ClickHouse's
Users-tab "Connection" field, Logs & Journals' Connection field) match
against the underlying host too, not just the label you gave it — typing
an IP finds a connection named something else entirely, same as typing
its name would.

### Logs & Journals Reader

Its Connections tab lists every `~/.ssh/config` host directly, right
alongside anything you've explicitly saved as a profile (with password) —
no separate "add it first" step. Picking one of these fills the form so
you can view its logs immediately, or hit Save if you want it to stick
around as a real profile (e.g. to attach an SSH password). Saved profiles
and `~/.ssh/config` hosts share one scrollable, clickable list, so this
works the same however many hosts you have.

Then a Viewer tab that runs one of two read-only remote commands:

- **Journal** — `journalctl`, optionally scoped to a systemd unit
  (`nginx.service`) and/or a `--since` window (`1 hour ago`, `2024-01-01`),
  with server-side text search (`-g`) so the search actually reaches back
  further than whatever's in the last N lines.
- **File** — `tail -n <lines>` on any path (defaults to `/var/log/syslog`),
  with a **Browse** button that lists the remote `/var/log` tree (or
  wherever you point it) over SSH so you don't have to already know the
  exact filename.

Both modes share a **Priority** filter (`All` down through `Emerg`) —
`journalctl -p` for Journal mode; for File mode, since plain text files
have no structured severity, it's a best-effort keyword match (picking
`Warning` greps for `warn|error|crit|alert|emerg` and everything more
severe, same idea `journalctl -p` uses). **Auto-refresh** re-runs the same
query every 5s for a rough `tail -f` feel without holding a long-lived
streaming connection open.

![Logs & Journals Reader demo](docs/logs-demo.gif)

### MySQL / PostgreSQL: direct connection vs. SSH tunnel

Each connection profile can either dial the database directly, or open an
SSH tunnel first (like `ssh -L`) and connect through that — useful when the
database only listens on a jump host's internal network. Toggle "Use SSH
Tunnel" in the connection form; the extra SSH Host/Port/User/Key/Password
fields appear once it's on. Either way, connect using a database user that
has user-management privileges — the connection form reminds you of this
(root / a MySQL admin user with `CREATE USER`/`GRANT`, or the `postgres`
superuser / a role with `CREATEROLE`).

![MySQL User Manager demo](docs/mysql-demo.gif)
![PostgreSQL User Manager demo](docs/postgresql-demo.gif)

### ClickHouse User Manager

Direct `SQL` mode issues real `CREATE USER`/`GRANT` statements over
ClickHouse's HTTP interface. Legacy `SSH (XML)` mode instead writes
`/etc/clickhouse-server/users.d/<username>.xml` over SSH — one file per
user — for deployments that provision users that way instead of through
SQL; a **Tag Mode** field picks which root tag (`<users>`/`<clickhouse>`/...)
that generated file uses, matching whatever the rest of the server's config
already expects.

![ClickHouse User Manager demo](docs/clickhouse-demo.gif)

### GoDaddy DNS Manager

Opening the Records tab auto-fetches every configured account's records
the first time (as long as at least one account is set up), and picking
an account or domain from the Fetch box's dropdowns re-fetches
automatically too — no separate "Fetch" click needed unless you want a
manual refresh. Press `y` on a selected record to copy its Value to the
clipboard (the IP an A record points at, say).

![GoDaddy DNS Manager demo](docs/godaddy-demo.gif)

### Cloudflare DNS Manager

Same shape as the GoDaddy manager (Accounts / Records tabs, Fetch, global
Search, Add/Edit/Delete modals), authenticated with a single scoped API
Token instead of a key+secret pair — create one under
My Profile → API Tokens with `Zone.Zone` (Read) and `Zone.DNS` (Edit)
permissions rather than reusing the legacy Global API Key, which grants
unscoped access to the whole account. "Test Token" confirms it's valid and
reports how many zones it can see.

Two real differences from GoDaddy, both because Cloudflare's API is
better-shaped for this: every record has a stable ID, so Update is a
genuine `PUT` by that ID instead of GoDaddy's delete-then-recreate
workaround; and A/AAAA/CNAME records get a **Proxied** toggle (Cloudflare's
orange-cloud proxy/CDN, versus grey-cloud DNS-only) right in the Add/Edit
form. TTL follows Cloudflare's own convention — `1` means "Automatic" and
is the default for new records; the table shows it as `Auto`.

![Cloudflare DNS Manager demo](docs/cloudflare-demo.gif)

### Kernel Tuner

A curated catalog of 134 kernel tunables, grounded in the kernel's own
[sysctl documentation](https://www.kernel.org/doc/html/latest/admin-guide/sysctl/) —
sysctl keys, a handful of sysfs-backed knobs (CPU governor, I/O scheduler,
transparent hugepage, energy/performance bias), and `/etc/security/limits.d`
entries — each with a plain-English description, the actual *why* (including
honest tradeoffs, not just "set this to go fast"), and per-scenario
recommended values. Four tabs: **Target** (local or a remote host over SSH),
**Catalog** (filter by category — Network, Memory/VM, Filesystem & Limits,
CPU & Scheduler, Security Hardening, Containers & Virtualization — or pick a
usage profile — Desktop, Network/Traffic/Web Server, Database/Big Data,
Gaming Server, AI/Compute Server, Security Hardening, Container/Kubernetes
Host, Low-Latency/Real-Time, Laptop/Power Saving, Storage/NAS/File Server —
to bulk-stage its recommendations, still hand-editable afterward), **Review**
(the staged diff, Apply All/Clear All), **Revert** (history of everything
atk changed on that target, revert one entry or all of them).

Applying a value only ever runs `sysctl -w` (or the sysfs/limits
equivalent) at runtime — `/etc/sysctl.conf` and `/etc/security/limits.conf`
are never touched unless you explicitly opt into persisting, at which point
it drops a scoped `/etc/sysctl.d/99-atk-tuning.conf`, a small systemd
oneshot unit to replay sysfs values at boot, or the relevant `limits.d`
entry. Revert knows about that distinction too, and cleans up the
persisted entry along with the live value.

Kernel Tuner in action — connect to localhost, browse the catalog,
bulk-stage a whole "Gaming Server" profile in one keypress, and review the
diff before anything touches the real system:

![Kernel Tuner demo](docs/kerneltuner-demo.gif)

### SSL Certificate Manager

Remote-only — a certificate belongs to the server being administered, not
whatever machine happens to run `atk`. Connect over SSH and it finds
whatever's actually listening on `:443` (`ss -ltnp` resolves the PID to a
binary, identifying nginx or apache and its version), then reads the
*live* config straight off the server (`nginx -T`, or the vhost files
`apache2ctl -S` points at) rather than guessing, so every domain
(`server_name`/`ServerName`+`ServerAlias`) and cert/key/CA path shown is
exactly what the web server itself would use. One batched `openssl x509`
call gets every cert's expiry in a single round trip; the table sorts
soonest-to-expire (and anything that failed to read) to the top.

Updating a cert walks a local file picker for the new certificate, then a
keyboard-only prompt asking whether a separate CA/chain file is also
needed — nginx's `ssl_certificate`/`ssl_certificate_key`/`ssl_trusted_certificate`
and Apache's `SSLCertificateFile`/`SSLCertificateKeyFile`/`SSLCertificateChainFile`
both distinguish "the cert" from "a separate CA" as two different
directives, and atk handles both shapes: if the CA already lives in its
own file, that file gets replaced too; if it doesn't and you supply one
anyway, atk adds the directive itself (marked with an `atk:BEGIN`/`atk:END`
comment block so it's easy to find and remove by hand later). Every write
is preceded by a backup of what was there, followed by the web server's
own config test (`nginx -t` / `apachectl -t`) — only a passing test
triggers a reload; a failing one rolls the backup straight back and never
touches the running service.

![SSL Certificate Manager demo](docs/sslcert-demo.gif)

### Config Syntax Checker

Validates JSON, TOML, YAML/YML, and XML — local files or ones on a remote
host over SSH, picked the same way (Local/Remote is chosen on a Target
tab, same as Kernel Tuner). The format is guessed from the file's
extension, or can be forced by hand. A file picker (browsing over the
same local-or-SSH connection, not just the local filesystem) is one
keypress away — hit `Enter` on the Path field or press Browse — but you
can just as well paste or type a path directly.

Errors show up in a large scrollable window, not the small history log,
since a real parser error is often several lines with a line/column
pointer that's worth actually being able to read. From there, an invalid
file can be sent through a best-effort automatic fixer — but only after
an explicit, keyboard-only confirmation, since that step writes to the
file (a timestamped backup is kept regardless). The fixer only touches
unambiguous formatting mistakes, never anything that requires guessing
the author's intent: stray trailing commas and `//`/`/* */` comments in
JSON, tab-indentation in YAML, an unescaped `&` in XML, plus BOM/smart-quote
cleanup everywhere. Structural breakage — an unclosed bracket, a missing
`:`/`=`, a mismatched tag — is deliberately left alone and reported as-is,
since there's more than one plausible fix and guessing wrong would corrupt
the file's structure rather than just its formatting.

## CLI (scriptable, non-interactive)

The SSH User Manager also has a non-interactive CLI, useful for scripting
(the ClickHouse and GoDaddy modules are TUI-only):

```bash
atk ssh-user profiles list
atk ssh-user profiles add --name deploy --key "ssh-ed25519 AAAA... me@host"
atk ssh-user profiles delete --name deploy

atk ssh-user user add --server 10.0.0.5,10.0.0.6 --profile deploy
atk ssh-user user remove --server 10.0.0.5 --profile deploy

atk ssh-user settings show
atk ssh-user settings set --ssh-user root --ssh-key-path ~/.ssh/id_ed25519 --port 22
```

## Keybindings

Every screen follows the same pattern:

| Key | Action |
|---|---|
| `Tab` / `Shift+Tab` | Next / previous field |
| `↑` / `↓` | Also moves between fields (or table rows / dropdown options when focused on one) |
| `Enter` | Activate the focused button, or open a dropdown |
| `F1`..`F4` | Switch tab within a tool |
| `Esc` | Close a modal / dropdown, otherwise go back to the home menu |
| `Ctrl+C` | Quit from anywhere (asks first if native SSH sessions are open) |
| `Ctrl+Y` | Copy the History panel to the clipboard |
| `Ctrl+↑` / `Ctrl+↓` | Scroll the History panel |
| `F9` / `Shift+F9` | Cycle the color theme forward / backward (see Themes below) |
| `F12` | Toggle mouse capture on/off (see Mouse support below) |
| `u` | On the home menu, when a new release is available: quit and run `atk update` |

The SSH Server Manager's server list has its own richer keymap (`F1`
Servers / `F2` Tags, then on a row): `Enter` connect, `a` add, `e` edit,
`d` delete, `p` pin/unpin, `t` edit tags, `c` copy the `ssh` command,
`g` ping, `f`/`x` start/stop port forwarding, `r` refresh, `s`/`S` change
sort field/direction, `/` search.

On its Sessions tab (`F3`) every key goes to the server while the terminal
has focus, `Ctrl+C`, `Esc` and the `F` keys included. The exceptions are
`Shift+PgUp`/`Shift+PgDn` (scroll back) and `Ctrl+↓`, which moves focus to
the file panel (`Ctrl+↑` goes back; `Ctrl+]` does both). In the file panel: `Tab` switch side, `Enter` open a
directory, `Backspace` go up, `g` go to a path, `c` (or `F5`) copy the
selected entry to the other side, `m` switch between scp and rsync, `x`
cancel the running transfer, `r` refresh, `[`/`]` switch session, `d`
disconnect, `Esc` back to the terminal. The letters also work on Russian and
Ukrainian keyboard layouts. `F1`/`F2` return to the server list
from here without closing anything.

## Mouse support

atk is keyboard-first: every action reachable by mouse is reachable the
same way by keyboard, so mouse capture is **off by default**. With it off,
the terminal handles clicks and drags itself, which means native text
selection and its usual copy shortcut (Ctrl+Shift+C, Cmd+C, right-click,
...) just work, untouched by the app.

`F12` turns capture on for anyone who wants it. Once on, every screen's
tab bar, tables, buttons, and input fields are clickable — click a tab to
switch to it, click a table row to select and open/load it (the same
thing `Enter` does), click a field to focus it, click a button to
activate it, and scroll the wheel over a table/list — including the
History log panel every screen has — to move the selection or scroll the
text. GoDaddy's Add/Edit DNS Record dialog has full click support too
(fields, the type toggle, the pending list, Save/Cancel). A few dense
modal forms (the SSH Server Manager's full Add/Edit Server dialog, the
MySQL/PostgreSQL/ClickHouse Add/Edit User dialogs) are keyboard-only even
with capture on, since their forms are dense enough that Tab navigation is
still the fastest way through them.

Capture only requests click and scroll reporting, not continuous motion
tracking — some terminals otherwise flood the input stream with a mouse
event per pixel of movement, which queues up ahead of keystrokes and
makes keyboard input feel broken under mixed mouse+keyboard use.

## Themes

`F9` cycles the color theme (`Shift+F9` goes back); the current one is
shown on the home screen. 16 in total — atk's original hand-picked
palette (`Classic`, the default, so a fresh install looks exactly like it
always has) plus 15 ported from
[ratatui-themes](https://github.com/ricardodantas/ratatui-themes)
(MIT-licensed; colors copied in directly rather than taken as a
dependency, since that crate targets ratatui 0.30 and atk is on 0.29):
Dracula, One Dark Pro, Nord, Catppuccin Mocha, Catppuccin Latte, Gruvbox
Dark, Gruvbox Light, Tokyo Night, Solarized Dark, Solarized Light, Monokai
Pro, Rosé Pine, Kanagawa, Everforest, and Cyberpunk.

Each of those ships a 10-color semantic palette (`accent`, `bg`, `fg`,
`muted`, `selection`, `error`, `warning`, `success`, `info`, ...) that
predates and doesn't map 1:1 onto atk's own 11-color shape (three
background tiers, two foreground tiers, a border tone, a title tone, an
accent, and three semantic colors) — every screen was written against
exactly those 11, long before a theme system existed. `src/tui/theme.rs`
derives one from the other with the same fixed rule for every theme
(background tiers step from `bg` *toward* `selection`, never toward `fg`,
so it works the same direction on light and dark themes alike) rather
than hand-tuning each theme individually.

The choice is saved to `theme.json` the moment you cycle it — no separate
save step — and reloaded on the next launch.

## Releasing

```bash
# 1. bump the version in Cargo.toml: version = "1.1.0"
cargo build                # refreshes Cargo.lock
# 2. commit and push
git commit -am "atk 1.1"
git push
# 3. tag = the version with a v (v1.1 and v1.1.0 both match 1.1.0)
git tag v1.1
git push origin v1.1
```

[release.yml](.github/workflows/release.yml) checks that the tag matches
`Cargo.toml`, runs the tests, builds the x86_64 and aarch64 binaries,
smoke-tests them and publishes the release with notes generated from the
commits (editable on the release page). After that `atk update` offers the
new version and the install link points at it.

## Why one binary

Ten sysadmin tools, one static Rust binary, one shared config directory —
easier to ship to a server or a teammate than juggling separate toolchains,
install paths, and configs, with consistent keybindings/theme across every
tool.

---

Made by [or1k.net](https://or1k.net).
