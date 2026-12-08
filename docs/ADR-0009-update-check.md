# ADR-0009: Update check — opt-in, one request, WinHTTP

## Status

Accepted. Version comparison, reading GitHub's answer, the once-a-day
schedule and the settings are covered by unit tests with a stand-in for
the network; the request itself against GitHub, offline and rate-limited
is still to be checked on a desktop (see TEST-MATRIX.md, "Update check").

## Context

Resonance is installed by hand from a ZIP or through winget and has no
updater. A user only learns of a new release by looking for one. The
roadmap asks for an opt-in check against GitHub's releases, with no
telemetry, that never downloads or installs anything.

Two choices needed deciding: how the request is made, and what it may
send and when.

## Decision

- **Opt-in, off by default.** `Settings.check_for_updates`, read leniently
  like every other setting: a document written before it existed, or one
  holding anything but a boolean, reads as off. Nothing is ever sent while
  it is off, except when the user presses "Check now" in Settings, which
  is the user asking for that one request.
- **When.** About once a day: a check is due when the last answer is
  20 hours old or more (`update::is_due`), so a machine started a little
  earlier each morning still checks daily, and never twice in a working
  day. The automatic check first looks 20 s after startup (so a start at
  sign-in does not race the network coming up), then again every hour
  while Resonance keeps running, sleeping in between; a look that is not
  due sends nothing. A last-check time ahead of the clock, which only a
  clock set back can leave, counts as due rather than holding the check
  back for as long. Only an answer counts as a check: a request that never
  reached GitHub (offline) is tried again at the next look. When the last answer came and the newest release a check found
  are stored (`last_update_check`, `known_update`) and belong to the
  machine: an export leaves them out and an import keeps this machine's.
  The switch itself travels with the settings in an export.
- **What is sent.** To GitHub, one
  `GET https://api.github.com/repos/ayberkaarda/ResonancePI/releases/latest`
  with three headers: `User-Agent: Resonance/<version>` (the same for
  every installation of a release), `Accept: application/vnd.github+json`
  and `X-GitHub-Api-Version: 2022-11-28`. No cookies (disabled on the
  request), no credentials of any kind (authentication disabled, automatic
  logon set to never), no identifier, no settings, no device or
  application names. Redirects are not followed
  (`WINHTTP_DISABLE_REDIRECTS`): a 3xx answer is reported as unexpected
  rather than repeated elsewhere, so that GET is the only request GitHub
  gets. GitHub sees what any HTTPS request shows it: the address it comes
  from and the time.
- **Proxies.** The system's proxy settings apply
  (`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`). With Windows' default
  "Automatically detect settings", WinHTTP may first look for a proxy
  (WPAD, by DHCP and DNS on the local network) and fetch its PAC file;
  when a proxy is used, the request goes through it (a `CONNECT` to
  `api.github.com:443` carrying the same `User-Agent`), and the proxy sees
  the host name but not the encrypted request. This is Windows' own
  discovery, the same any WinHTTP application triggers, and it sends
  nothing of Resonance's beyond that.
- **What is read.** `tag_name`, `draft`, `prerelease` and `html_url`. A
  draft or a pre-release (by its flag or by a `-` in its tag) is ignored;
  `tag_name` is compared as semver, with or without a `v`, against
  `CARGO_PKG_VERSION`. 404 (nothing published yet) is "up to date"; 429,
  or 403 with `X-RateLimit-Remaining: 0`, is "rate limited"; anything
  else that is not 200, a body that is not a release, or one over 1 MiB is
  "unexpected"; no answer at all is "offline". A check that fails does
  not hide a release a check already found: it stays shown. The link
  opened is `html_url` only when it is a clean path under this project's
  releases on `github.com` (every segment non-empty, not `.` or `..`, no
  percent escape, backslash, query or fragment), otherwise the newest
  release's page; it is opened with `ShellExecuteW` on a thread of its
  own, and only when the user clicks.
- **Nothing is downloaded or installed.** A newer release is named in
  Settings with an "Open release page" link, hinted at with a dot on the
  settings gear, and announced once per release with a toast when the
  automatic check finds it.
- **HTTP through WinHTTP.** The request is made with WinHTTP through the
  `windows` crate the interface already depends on: one more feature of
  that crate (`Win32_Networking_WinHttp`), bindings only, linking to
  `winhttp.dll`, which every supported Windows has. TLS, certificate
  validation and the system's proxy settings
  (`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`) come from Windows. Timeouts:
  5 s to resolve, connect and send, 10 s to receive. The answer is read
  with `serde_json`, already in the build through `resonance-state`. The
  request runs on its own short-lived thread, never on the interface's or
  the audio threads.

## Alternatives considered

- **`reqwest`** (with `rustls` or `native-tls`): brings an async runtime
  (`tokio`) or its blocking wrapper, `hyper`, and a TLS stack, hundreds of
  KB to megabytes of binary and a long tail of crates for one GET a day.
  Rejected.
- **`ureq`**: small and blocking, but still ships its own TLS (`rustls`,
  `ring`, webpki roots) unless pointed at `native-tls`, and its own proxy
  handling, which would ignore the system's settings. Rejected for the
  binary size and the second TLS stack.
- **WinINet** (`InternetOpenUrl`): also built in, but meant for
  interactive applications: it shares the user's Internet Explorer cache
  and cookie store, which is exactly what this request must not touch.
- **Asking without opt-in, or checking on every start**: rejected by the
  privacy stance above. A tray utility that starts with Windows would
  otherwise contact a server on every sign-in without being asked.

## Consequences

- The release binary grows by a few kilobytes (see the PR description for
  the measured delta), with no new crate and no new license.
- GitHub's unauthenticated rate limit (60 requests an hour per address) is
  far above one request a day; behind a shared address it can still be
  reached, which the settings say, and the check is due again the next
  day.
- A network that only allows a proxy needing credentials cannot be used:
  credentials are never sent. The check then reports "offline" or
  "unexpected", and nothing else changes.
- Release tags must stay semver with an optional `v` (the release workflow
  already requires `v<workspace version>`), or the check reads the answer
  as unexpected.
