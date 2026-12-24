# Releasing clipuh

Releases are built and published by [`.github/workflows/release.yml`](../.github/workflows/release.yml)
in [jona1502/Clipuh](https://github.com/jona1502/Clipuh). Only pushing a version tag releases;
merging a pull request never does, and CI never creates or pushes tags.

## Executable

The `clipper-app` package builds one binary, `clipuh` (`clipuh.exe` on Windows). The
internal package and crate names stay `clipper-*`.

```text
cargo run -p clipper-app --bin clipuh                          # debug build, with console
cargo build --release --locked -p clipper-app --bin clipuh     # target/release/clipuh.exe
```

Renaming the executable does not move any user data: settings, logs, the clip library and
the single-instance lock are keyed by the app name, not by the executable file name. Only a
"Start with Windows" entry written by a build that was still named `clipper-app.exe` points
at the old file; the setting then shows as off and turning it on again rewrites it.

## Cutting a release

1. Set `workspace.package.version` in `Cargo.toml` to the new version (for example `0.1.1`)
   and merge that change to `main` through a normal PR.
2. Tag the merged commit on `main` and push the tag:

   ```text
   git switch main && git pull --ff-only
   git tag -a v0.1.1 -m "clipuh v0.1.1"
   git push origin v0.1.1
   ```

3. The workflow then:
   - checks the tag format, that the tag points at a commit on `main`, and that the tag
     equals `v` + the Cargo version of `clipper-app` (a mismatch fails the run; nothing
     edits `Cargo.toml` for you);
   - runs the same Format, Clippy and Tests jobs as PR CI (`ci.yml`, reused through
     `workflow_call`) on the tagged commit;
   - builds `cargo build --release --locked -p clipper-app --bin clipuh` on `windows-latest`
     and packages it with [`scripts/release/package.ps1`](../scripts/release/package.ps1);
   - runs a real update with a test app
     ([`test-update.ps1`](../scripts/release/test-update.ps1)), then builds the installer and
     the update package ([`package-velopack.ps1`](../scripts/release/package-velopack.ps1),
     which wraps Velopack's setup in the Inno Setup wizard, see
     [Setup wizard](#setup-wizard)) and smoke-tests the installer
     ([`test-installer.ps1`](../scripts/release/test-installer.ps1));
   - builds the Linux x86_64 archive on `ubuntu-24.04` (job `Build Linux x86_64`, see
     [Linux](#linux)), in parallel to the Windows build;
   - waits for the `release` environment (if it has required reviewers), verifies the
     checksum and creates the GitHub Release with `gh release create --verify-tag`.

   Publication is skipped if any earlier job fails. It also fails, without changing
   anything, if a release for the tag already exists.

`v0.1.0` is already taken: a prerelease with a manually attached executable was published
for it on 2026-11-15, before this workflow existed. Do not move that tag; the first release
built by this workflow needs a new version.

### Accepted tags

`vMAJOR.MINOR.PATCH` (`v0.1.0`, `v0.1.1`, `v1.0.0`) and prereleases
`vMAJOR.MINOR.PATCH-alpha.N`, `-beta.N`, `-rc.N`, which are published as GitHub
prereleases. Leading zeros, build metadata (`+…`) and other suffixes are rejected.
[`scripts/release/check-version.sh`](../scripts/release/check-version.sh) does the check;
`scripts/release/check-version.test.sh` tests it and runs in every release workflow run.

### Assets

Linux assets are listed under [Linux](#linux); Windows:

| File | Contents |
| --- | --- |
| `clipuh-vX.Y.Z-windows-x64.zip` | `clipuh.exe`, `THIRD_PARTY_NOTICES.md` |
| `clipuh-vX.Y.Z-windows-x64.zip.sha256` | `<sha256>  clipuh-vX.Y.Z-windows-x64.zip` (`sha256sum -c` format) |
| `clipuh-setup.exe` | Setup wizard (Inno Setup; per user, no admin rights) that runs Velopack's installer |
| `clipuh-setup.exe.sha256` | Checksum in the same format |
| `ClipuhApp-X.Y.Z-full.nupkg` | Package that installed copies download |
| `releases.win.json` | Update feed: version, size and checksum of the package |

Do not rename, replace or remove the last two on a published release: the updater reads them.
Velopack's own one-click `Setup.exe` is only embedded in `clipuh-setup.exe`, it is not a release
asset.

`clipuh.exe` is self-contained: icons, sounds and the window icon are compiled in, and Media
Foundation, Direct3D 11 and WASAPI are part of Windows. The packaging script checks that the
executable is a 64-bit GUI-subsystem image and that the archive holds exactly the expected
files. The ZIP keeps the executable name stable (`clipuh.exe`) while the download name
carries the version.

The checksums detect corrupted downloads. They are not signatures: builds are **not
code-signed** yet, which is a separate release task.

## Setup wizard

`clipuh-setup.exe` is a wizard built with [Inno Setup 6](https://jrsoftware.org/isinfo.php)
from [`clipuh-setup.iss`](../scripts/release/clipuh-setup.iss) by
[`package-wizard.ps1`](../scripts/release/package-wizard.ps1), which `package-velopack.ps1`
runs after `vpk pack`. The wizard only asks questions (language: German or English by the
Windows language; folder; optional desktop shortcut; launch clipuh at the end) and then runs
Velopack's silent setup (`--silent --installto <folder>`). Velopack still does the real
install, owns the Start menu shortcut, the "Apps & features" entry, the uninstaller and the
updates. The wizard is not uninstallable and writes no uninstall entry of its own.

- **ISCC:** the release job uses the Inno Setup preinstalled on `windows-latest`
  (`package-wizard.ps1` finds `ISCC.exe` through `PATH` or the usual install folders and fails
  clearly if it is missing; the script itself needs Inno Setup 6.3 or newer and the bundled
  German language file). Locally: `winget install JRSoftware.InnoSetup`, then
  `package-velopack.ps1` as before.
- **Install folder:** the user picks a *parent* folder (default `%LOCALAPPDATA%`); clipuh is
  always installed into `<parent>\ClipuhApp`, so the default stays `%LOCALAPPDATA%\ClipuhApp`.
  Velopack deletes the whole folder when clipuh is uninstalled, which is why the wizard never
  installs into a folder the user names directly. The wizard refuses (also for
  `/VERYSILENT /DIR=...`):
  - a parent that is not on a fixed local drive (network, removable and missing drives; a
    `subst` drive is not detected);
  - a parent under Program Files or Windows (checked after expanding 8.3 short names;
    junctions and symbolic links are not resolved, so a link below an allowed folder can
    still lead there), or one that is not writable;
  - a parent that is, or lies inside, a clipuh installation (`Update.exe`, `current\clipuh.exe`
    and `packages`);
  - a `ClipuhApp` folder that exists, is not empty (or cannot be read) and is not a clipuh
    installation;
  - a second installation: clipuh is already installed for this user in another folder
    (Velopack's "Apps & features" entry, or `%LOCALAPPDATA%\ClipuhApp`). The "Apps & features"
    entry and the Start menu shortcut are shared, so a second install would orphan the first.
    The message names the existing folder: uninstall first, or choose its parent folder to
    install over it. A stale entry whose folder no longer holds clipuh is ignored.

  A reinstall over an existing clipuh install in the same folder is allowed.
- **A running clipuh:** it would lock the folder. In the wizard, the Ready page asks "clipuh
  is running. Close it and continue?" and then asks clipuh to exit
  ([`clipuh-processes.ps1`](../scripts/release/clipuh-processes.ps1); it never kills a
  process, and only looks at `clipuh.exe` inside the folder being installed into):
  1. **Quit request:** the helper sets the named event `Local\clipuh-quit`
     (`single_instance::request_quit`), which clipuh listens on from the version that added
     it. clipuh then takes the same path as "Exit clipuh" in the tray menu: an active
     recording is finished, the hotkey and tray icon are released, the lock is dropped last.
     The helper waits up to 30 seconds. It uses the event only if every `clipuh.exe` of the
     session lives in the install folder, because the event is per session, not per folder.
     The event is in the session's `Local\` namespace with the default security descriptor:
     any process of the same user can ask clipuh to exit, which is no more power than
     sending input to its tray icon; other users cannot.
  2. **Older versions** (no such event): `WM_CLOSE` to every window of the process, waiting
     15 seconds. That quits clipuh only when "minimize to tray" is off; by default the window
     just hides. The wizard then asks the user to choose "Exit clipuh" in the tray menu and
     click Retry; Cancel stays on the Ready page.

  A silent install fails with exit code 7 while clipuh runs, unless `/CLOSEAPPS` is given,
  which makes the same exit request (up to 45 seconds in all). Inno Setup's own
  `CloseApplications` (Restart Manager) is switched off: it ends applications through
  `WM_ENDSESSION` and forced termination, which clipuh does not handle gracefully.
- **Uninstall:** in the Windows settings (Velopack's entry). It deletes the whole `ClipuhApp`
  folder; settings, logs and clips are stored elsewhere and are not touched.
- **Desktop shortcut:** optional (off by default). It points at `ClipuhApp\current\clipuh.exe`
  like Velopack's Start menu shortcut, and Velopack's uninstaller removes it (checked by
  `test-installer.ps1`).
- **License page:** shown only if a `LICENSE` file exists in the repository root when the
  wizard is built. There is none yet, see [licensing.md](licensing.md).
- **Silent install:** `clipuh-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /DIR=<parent> /LOG=<file>`
  (`/TASKS=desktopicon` adds the shortcut, `/CLOSEAPPS` see above). Exit code 0 is success,
  7 means the wizard refused (see the log; messages are in the system language), 3 means
  Velopack's setup failed (its log is `%TEMP%\clipuh-velopack-setup.log`). The silent install
  never starts clipuh (Velopack's `--silent` does not launch it either).
- **Test:** `pwsh scripts/release/test-installer.ps1 -Setup dist/velopack/clipuh-setup.exe -Version X.Y.Z`.
  Always: the process helper (closing a stand-in for clipuh, not killing one that refuses) and
  the refusals that touch nothing. On a machine without a clipuh installation (the release
  runner): installing into a temporary parent, the entry, shortcuts, a second install being
  refused, the running-clipuh cases, a Velopack failure, reinstall and uninstall. The Velopack
  entry and the Start menu shortcut are per user and shared with a real installation, so the
  installing cases are skipped when one exists (also `%LOCALAPPDATA%\ClipuhApp` or a
  `clipuh` autostart entry); the script never saves or restores anything.

## Updates

Copies installed with `clipuh-setup.exe` update themselves with
[Velopack](https://velopack.io) (`crates/clipper-update`). The portable ZIP and the 0.1.1
installer cannot; Settings → General says so there.

- **Check:** shortly after the start and every 6 hours, clipuh asks the GitHub API for the
  releases of `jona1502/Clipuh`, without credentials. The check can be turned off. Stable
  versions only see stable releases; prerelease versions also see prereleases.
- **Download and restart:** only when the user clicks. A downloaded update is never installed
  by just starting clipuh again.
- **Busy:** the restart is refused during a recording, a clip save, an editor export, an audio
  test, a library change, another file export or import, or while Instant Replay starts or
  stops. A running Instant Replay does not block it, but its buffer is cleared.
- **Order:** clipuh shuts down normally first. Velopack's updater starts last, because it
  waits only 60 seconds for clipuh to exit.
- **Failed start:** if clipuh cannot start (for example because it rejects the settings file),
  it offers a newer version after the error message.

**Trust:** the updater checks the size and checksum of a package against `releases.win.json`,
which comes from the same release. It does not check a code signature. Anyone who can publish
releases in this repository can therefore ship an update to every user: protect the account,
the `v*` tags and the `release` environment (see below). Signing the files alone would not
change this; the updater would also have to check the signature.

**Fixed values:**

- The pack id `ClipuhApp` must never change. It must not be `clipuh` either: Velopack installs
  to `<chosen folder>\<pack id>` (default `%LOCALAPPDATA%`) and deletes that folder on
  uninstall, and `%LOCALAPPDATA%\clipuh` holds the logs. The wizard's `AppId` GUID is separate
  and must stay different from the pack id.
- The repository in `crates/clipper-update/src/lib.rs` is compiled in. If it moves, installed
  copies depend on GitHub's redirect.
- The `velopack` crate and `vpk` must have the same version (`package-velopack.ps1` checks
  it). Update both together, including the `vpk` version in `release.yml`.

**A broken release:** publish a fixed, higher version. The updater never downgrades.

**Moving from the 0.1.1 installer:** it was built outside this repository (NSIS), installs to
`%LOCALAPPDATA%\Programs\clipuh` and uses the same Start menu and sign-in entries. Users must
uninstall it before they run the new setup. If a sign-in entry is still there, the new setup
points it at the new copy; otherwise users turn it on again in Settings. Before the first
Velopack release, check on a test machine that the old uninstaller keeps
`%APPDATA%\Clipper` (settings), `%LOCALAPPDATA%\Clipper` (replay cache) and the clips.

### Testing updates

`test-update.ps1` runs the real update path with a small test app in a temporary folder. It
installs nothing and does not touch clipuh or its data:

```text
dotnet tool install --global vpk --version 1.2.161
pwsh scripts/release/test-update.ps1
```

It covers installing with and without a restart afterwards, and a damaged package. It does not cover the installer (see [Setup wizard](#setup-wizard)), GitHub as the source or clipuh itself.
Before the first stable release with updates, publish two prereleases (for example
`v0.2.0-rc.1` and `v0.2.0-rc.2`) and, on a test machine, install the first, update to the
second, check the settings, clips and sign-in entry, try an update during a recording, and
uninstall.

## Linux

Assets (published next to the Windows files; checksum format identical):

| File | Contents |
| --- | --- |
| `clipuh-vX.Y.Z-linux-x86_64.tar.gz` | `clipuh`, `install.sh`, `dev.clipuh.Clipuh.desktop`, `icons/hicolor/<size>/apps/clipuh.png` (16 to 512), `THIRD_PARTY_NOTICES.md`, `README-LINUX.md` |
| `clipuh-vX.Y.Z-linux-x86_64.tar.gz.sha256` | `<sha256>  clipuh-vX.Y.Z-linux-x86_64.tar.gz` (`sha256sum -c` format) |

- **Build:** `Build Linux x86_64` runs on `ubuntu-24.04` (so the binary needs glibc 2.39 or
  newer), installs the -dev packages with
  [`scripts/release/install-linux-deps.sh`](../scripts/release/install-linux-deps.sh)
  (GStreamer and its base plugins, PipeWire/SPA, libclang for bindgen, plus GPUI's
  Wayland/xkbcommon/xcb/fontconfig/freetype packages; x11rb, zbus and ashpd are pure Rust; CI's Linux Clippy and test jobs use the same script) and runs
  `cargo build --release --locked -p clipper-app --bin clipuh`.
- **Packaging:** [`scripts/release/package-linux.sh`](../scripts/release/package-linux.sh)
  `VERSION [OUTDIR]` checks that the binary is an x86-64 ELF, assembles the archive from
  [`packaging/linux/`](../packaging/linux) (desktop file, `install.sh`, `README-LINUX.md`) and
  `assets/branding/`, checks the archive holds exactly the expected files and writes the
  checksum. The archive is reproducible (sorted, fixed owner and mtime).
- **Install:** `install.sh` copies into `~/.local/bin`, `~/.local/share/applications` and
  `~/.local/share/icons/hicolor` (`PREFIX=...` to change, `--uninstall` to remove). The
  workflow tests it in a temporary `HOME`. The desktop file is named `dev.clipuh.Clipuh.desktop`
  because that is the app id of the window (Wayland app_id / X11 class) and of the
  GlobalShortcuts portal registration, which needs an installed desktop file of that name.
- **Runtime dependencies** are not bundled: GStreamer 1.24+ (base, good, bad with the VA plugin
  for `vah264enc`, `gstreamer1.0-pipewire`, an AAC encoder such as gst-libav), PipeWire, `xdg-desktop-portal` with a desktop
  backend, a VA-API driver (AMD, Intel) or the proprietary NVIDIA driver, Vulkan drivers. The list for each distribution is in
  `README-LINUX.md`. An AppImage is not built: it could not bundle the host's GPU drivers and
  GStreamer plugins reliably, so the tar.gz is the only Linux asset for now.
- **No auto-update:** Velopack is Windows-only. Linux users download the next release and run
  `install.sh` again. Distribution packages (deb, rpm, Flatpak) are not part of the pipeline.
- **Licenses:** `about.toml` lists both `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu`,
  so `THIRD_PARTY_NOTICES.md` covers the dependencies of both builds. Regenerate it with
  `scripts/licenses/generate-notices.sh` whenever dependencies change; the `Licenses` CI job
  fails on a stale file.

Test packaging locally on Linux:

```text
cargo build --release --locked -p clipper-app --bin clipuh
scripts/release/package-linux.sh 0.0.0-test dist
(cd dist && sha256sum -c clipuh-v0.0.0-test-linux-x86_64.tar.gz.sha256)
mkdir /tmp/t && tar -xzf dist/*.tar.gz -C /tmp/t && HOME=/tmp/t/home /tmp/t/clipuh-*/install.sh
```

Before tagging, smoke-test the extracted build on a real Wayland and an X11 session:
portal permission prompt, capture, `vah264enc` encoding, tray icon, notifications.

## Dry runs

PRs that touch the release workflow, `ci.yml`, `scripts/release/`, `packaging/linux/`, `crates/clipper-update/`
or the `clipper-app` manifest/build script run the workflow up to the packaged artifacts (Windows and Linux, uploaded to the run for
14 days), using the version currently in `Cargo.toml`. The publish job never runs for PRs.
Publishing the installer and the update files has not been exercised yet; the first test
should be the prereleases described in [Testing updates](#testing-updates).

## Hardware validation

GitHub-hosted runners have no GPU, monitor or audio devices, so tests that need them are
`#[ignore]`d and do not gate a release. Before tagging, run on a real Windows machine:

```text
cargo test --workspace -- --ignored
```

and smoke-test the packaged `clipuh.exe`: it starts without a console window, shows the
clipuh icon, a second start activates the running window instead of starting another
instance, replay and recording work, and logs appear in `%LOCALAPPDATA%\clipuh\logs`.

## Repository settings (recommended)

- **Protected tags:** add a tag ruleset for `v*` that restricts creation, update and
  deletion to maintainers, so nobody else can trigger a release or move a published tag.
- **`release` environment:** add required reviewers so each publication waits for an
  explicit approval, and restrict its deployment refs to `v*` tags.
- **Branch protection on `main`:** require the CI checks, so release tags always point at
  reviewed, green commits.
- **Actions:** third-party actions in `release.yml` are pinned to full commit SHAs; the
  default `GITHUB_TOKEN` permission is read-only, and only the publish job, which runs no
  repository code, gets `contents: write`. No personal access token or secret is used.
- Rust build caches are only restored from `main` and the release's own tag scope, never
  from pull requests.

## Public repository

The updater and the download links need `jona1502/Clipuh` to stay public: release files of a
private repository are only available to signed-in users with access. The app must never
embed GitHub credentials to fetch them. Making the repository private again would stop
updates for every installed copy.

## Extending the pipeline

The jobs are split so later release work slots in without reshaping the workflow:

- **Code signing:** sign `clipuh.exe` in the `build` job before `package.ps1`. Pass the
  signing options to `vpk pack`, which also signs the updater and the installer; signing
  files after packing would break the checksums. Hold the key in a protected environment.
- **Public distribution:** add a publish target next to `publish`, again gated by the
  `release` environment.
