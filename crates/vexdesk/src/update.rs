//! Looking for a newer release of vexdesk on GitHub, and installing it.
//!
//! Only a build stamped with its release version (`VEXDESK_VERSION`, set by
//! the release job in `windows.yml`) looks. HTTP is Windows' own `curl.exe`
//! and the hash is CNG's, so the viewer carries no TLS stack. The digest
//! comes from the same GitHub release as the MSI: it catches a broken
//! download, not a compromised account. The Linux viewer has no updater, its
//! package manager updates it.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{bail, ensure, Context};
use serde::Deserialize;

/// The release this build is, if the release job stamped one.
pub const STAMP: Option<&str> = option_env!("VEXDESK_VERSION");
/// What `--version` says.
pub const VERSION_TEXT: &str = match STAMP {
    Some(version) => version,
    None => concat!(env!("CARGO_PKG_VERSION"), " (dev build)"),
};
/// Not `/releases/latest`: that may be a `v*` release.
const API: &str = "https://api.github.com/repos/VictoryTek/vexdesk/releases?per_page=30";
const REPO: &str = "https://github.com/VictoryTek/vexdesk";
/// How often a download's progress is looked at.
const POLL: Duration = Duration::from_millis(200);
/// The line `cmd` runs once the app has ended. The paths come in as
/// environment variables, which `cmd` expands once, so no `%` or `&` in them
/// is read as its own. `&`, not `&&`: a cancelled install reopens the old
/// version.
const HELPER_LINE: &str = r#"start "" /wait "%SystemRoot%\System32\msiexec.exe" /i "%VEXDESK_MSI%" /passive /norestart & start "" /d "%VEXDESK_DIR%" "%VEXDESK_EXE%""#;

/// A release version, `x.y.z`, ordered by number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u64; 3]);

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse::<u64>().ok()).flatten()
        });
        let version = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some(Self(version))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c] = self.0;
        write!(f, "{a}.{b}.{c}")
    }
}

/// A release newer than the running one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub version: Version,
    /// Of the MSI, in bytes.
    pub size: u64,
    /// Of the MSI, in hex.
    pub sha256: String,
}

impl Offer {
    fn msi_name(&self) -> String {
        msi_name(self.version)
    }

    fn msi_url(&self) -> String {
        let (version, name) = (self.version, self.msi_name());
        format!("{REPO}/releases/download/win-v{version}/{name}")
    }

    /// The release's page, for an install this app cannot update.
    pub fn page(&self) -> String {
        format!("{REPO}/releases/tag/win-v{}", self.version)
    }
}

fn msi_name(version: Version) -> String {
    format!("vexdesk-{version}-x86_64-windows.msi")
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: Option<u64>,
    digest: Option<String>,
}

/// The newest viewer release in GitHub's list, if it is newer than `own` and
/// has an MSI that can be checked.
pub fn pick(json: &str, own: Version) -> anyhow::Result<Option<Offer>> {
    let releases: Vec<Release> = serde_json::from_str(json).context("not a release list")?;
    let newest = releases
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| {
            let version = Version::parse(r.tag_name.strip_prefix("win-v")?)?;
            Some((version, r.assets))
        })
        .max_by_key(|(version, _)| *version);
    let Some((version, assets)) = newest.filter(|(version, _)| *version > own) else {
        return Ok(None);
    };
    let name = msi_name(version);
    let offer = assets.into_iter().find(|a| a.name == name).and_then(|a| {
        let sha256 = a.digest?.strip_prefix("sha256:")?.to_owned();
        let hex = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit());
        hex.then_some(Offer {
            version,
            size: a.size?,
            sha256,
        })
    });
    if offer.is_none() {
        tracing::warn!("release {version} has no {name} with a size and a SHA-256");
    }
    Ok(offer)
}

/// The version to compare releases with. A build without one does not check.
pub fn own_version(stamp: Option<&str>) -> Option<Version> {
    Version::parse(stamp?)
}

/// Whether a downloaded file of this size and digest is the offered MSI.
pub fn verify(offer: &Offer, size: u64, sha256: &str) -> anyhow::Result<()> {
    ensure!(
        size == offer.size,
        "the download is {size} bytes, not {}",
        offer.size
    );
    ensure!(
        sha256.eq_ignore_ascii_case(&offer.sha256),
        "the download's SHA-256 does not match the release's"
    );
    Ok(())
}

/// Whether `exe` is where the MSI puts it (it has no folder page), under one
/// of these Program Files folders.
pub fn installed_by_msi(exe: &Path, program_files: &[PathBuf]) -> bool {
    let exe = exe.to_string_lossy();
    program_files.iter().any(|dir| {
        let installed = dir.join("VexDesk").join("vexdesk.exe");
        exe.eq_ignore_ascii_case(&installed.to_string_lossy())
    })
}

/// Whether this running app is the MSI's install.
pub fn this_is_installed() -> bool {
    let program_files: Vec<PathBuf> = ["ProgramW6432", "ProgramFiles"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    std::env::current_exe().is_ok_and(|exe| installed_by_msi(&exe, &program_files))
}

/// What the check and the download report back.
#[derive(Debug)]
pub enum Event {
    Offer(Offer),
    /// Percent of the MSI downloaded.
    Progress(u8),
    /// The download failed, with why.
    Failed(String),
    /// The MSI is here and checked.
    Ready(PathBuf),
}

/// Where an update stands.
#[derive(Debug, Default)]
pub enum State {
    #[default]
    None,
    Offered(Offer),
    /// The user is asked to confirm.
    Confirming(Offer),
    Downloading(Offer, u8),
    /// The download failed; the button tries again.
    Failed(Offer, String),
}

impl State {
    pub fn confirming(&self) -> bool {
        matches!(self, State::Confirming(_))
    }

    pub fn offer(&self) -> Option<&Offer> {
        match self {
            State::None => None,
            State::Offered(o)
            | State::Confirming(o)
            | State::Downloading(o, _)
            | State::Failed(o, _) => Some(o),
        }
    }

    /// Ask the user, unless a download already runs.
    pub fn ask(&mut self) {
        if let State::Offered(o) | State::Failed(o, _) = self {
            *self = State::Confirming(o.clone());
        }
    }

    pub fn cancel(&mut self) {
        if let State::Confirming(o) = self {
            *self = State::Offered(o.clone());
        }
    }

    /// The user said yes: the release to download, once.
    pub fn confirm(&mut self) -> Option<Offer> {
        let State::Confirming(o) = self else {
            return None;
        };
        let offer = o.clone();
        *self = State::Downloading(offer.clone(), 0);
        Some(offer)
    }

    pub fn progress(&mut self, percent: u8) {
        if let State::Downloading(_, done) = self {
            *done = percent;
        }
    }

    pub fn failed(&mut self, reason: String) {
        if let State::Downloading(o, _) = self {
            *self = State::Failed(o.clone(), reason);
        }
    }
}

/// Look for a newer release on a thread of its own. Offline, rate limited or
/// answered with nonsense, it logs why and reports nothing.
pub fn spawn_check(own: Version, report: impl Fn(Event) + Send + 'static) {
    std::thread::spawn(move || match check(own) {
        Ok(Some(offer)) => report(Event::Offer(offer)),
        Ok(None) => tracing::info!("no newer release than {own}"),
        Err(e) => tracing::warn!("cannot check for updates: {e:#}"),
    });
}

fn check(own: Version) -> anyhow::Result<Option<Offer>> {
    let out = curl()?
        .args(["--max-time", "30"])
        .args(["-H", "Accept: application/vnd.github+json"])
        .arg(API)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("cannot run curl")?;
    ensure!(
        out.status.success(),
        "curl: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    pick(&String::from_utf8_lossy(&out.stdout), own)
}

/// Download and check the offered MSI on a thread of its own.
pub fn spawn_download(offer: Offer, report: impl Fn(Event) + Send + 'static) {
    std::thread::spawn(move || match download(&offer, &report) {
        Ok(msi) => report(Event::Ready(msi)),
        Err(e) => {
            tracing::warn!("cannot download the update: {e:#}");
            report(Event::Failed(format!("{e:#}")));
        }
    });
}

fn download(offer: &Offer, report: &impl Fn(Event)) -> anyhow::Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").context("no %LOCALAPPDATA%")?;
    let dir = PathBuf::from(local).join("VexDesk").join("update");
    // What an earlier update left behind.
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!("cannot empty {}: {e}", dir.display());
        }
    }
    std::fs::create_dir_all(&dir)?;
    let msi = dir.join(offer.msi_name());
    let fetched = fetch(offer, &msi, report).and_then(|()| {
        let bytes = std::fs::read(&msi)?;
        verify(offer, bytes.len() as u64, &sha256(&bytes)?)
    });
    if fetched.is_err() {
        let _ = std::fs::remove_file(&msi);
    }
    fetched.map(|()| msi)
}

fn fetch(offer: &Offer, to: &Path, report: &impl Fn(Event)) -> anyhow::Result<()> {
    let mut child: Child = curl()?
        // A stalled transfer ends; a slow one does not.
        .args(["--speed-limit", "1", "--speed-time", "60"])
        .arg("--max-filesize")
        .arg(offer.size.to_string())
        .arg("-o")
        .arg(to)
        .arg(offer.msi_url())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run curl")?;
    while child.try_wait()?.is_none() {
        let got = std::fs::metadata(to).map_or(0, |m| m.len());
        report(Event::Progress(percent(got, offer.size)));
        std::thread::sleep(POLL);
    }
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "curl: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

fn percent(got: u64, of: u64) -> u8 {
    (got.min(of) * 100 / of.max(1)) as u8
}

/// A program of Windows' own, by full path, so no other of its name on the
/// search path runs.
fn system32(program: &str) -> anyhow::Result<Command> {
    let root = std::env::var_os("SystemRoot").context("no %SystemRoot%")?;
    let mut cmd = Command::new(PathBuf::from(root).join("System32").join(program));
    crate::ssh::no_window(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(cmd)
}

fn curl() -> anyhow::Result<Command> {
    let mut cmd = system32("curl.exe")?;
    // `-q` first: no .curlrc of the user's changes the request.
    cmd.args(["-q", "--proto", "=https", "--fail", "-sS", "-L"])
        .args(["--connect-timeout", "10"])
        .args(["-H", &format!("User-Agent: vexdesk/{VERSION_TEXT}")]);
    Ok(cmd)
}

/// Start the hidden helper that installs `msi` and opens the app again. Call
/// it last: the app must be gone for the MSI to replace it. The helper is not
/// elevated, so neither is the app it starts; msiexec asks for itself. The
/// new app keeps `--no-clipboard`, so an update never turns sharing back on.
pub fn install_and_relaunch(msi: &Path, share_clipboard: bool) -> anyhow::Result<()> {
    let line = helper_line(share_clipboard);
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("the exe has no folder")?;
    let mut cmd = system32("cmd.exe")?;
    // Not the install folder, which the helper would hold open.
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.current_dir(root);
    }
    cmd.env("VEXDESK_MSI", msi)
        .env("VEXDESK_EXE", &exe)
        .env("VEXDESK_DIR", dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // `/s` strips the outer quotes and keeps the rest as written.
        cmd.raw_arg(format!("/d /v:off /s /c \"{line}\""));
    }
    #[cfg(not(windows))]
    cmd.args(["/c", &line]);
    cmd.spawn().context("cannot run cmd.exe")?;
    Ok(())
}

fn helper_line(share_clipboard: bool) -> String {
    let flag = if share_clipboard {
        ""
    } else {
        " --no-clipboard"
    };
    format!("{HELPER_LINE}{flag}")
}

/// Show `url` in the default browser.
pub fn open_page(url: &str) {
    let opened = std::env::var_os("SystemRoot")
        .context("no %SystemRoot%")
        .and_then(|root| {
            Command::new(PathBuf::from(root).join("explorer.exe"))
                .arg(url)
                .spawn()
                .context("cannot run explorer.exe")
        });
    if let Err(e) = opened {
        tracing::warn!("cannot open {url}: {e:#}");
    }
}

/// The SHA-256 of `bytes` in hex, by Windows CNG.
#[cfg(windows)]
fn sha256(bytes: &[u8]) -> anyhow::Result<String> {
    use windows_sys::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
    let len = u32::try_from(bytes.len()).context("too large to hash")?;
    let mut hash = [0u8; 32];
    // SAFETY: the pseudo-handle needs no opening, there is no secret, and
    // both buffers are given with their own lengths.
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            std::ptr::null(),
            0,
            bytes.as_ptr(),
            len,
            hash.as_mut_ptr(),
            hash.len() as u32,
        )
    };
    if status < 0 {
        bail!("BCryptHash failed: {status:#x}");
    }
    Ok(hash.iter().map(|b| format!("{b:02x}")).collect())
}

/// The Linux build is for the tests; it installs nothing.
#[cfg(not(windows))]
fn sha256(_bytes: &[u8]) -> anyhow::Result<String> {
    bail!("updates are for Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "5c3e65cd0d89e3a80bf1b054e8bc7005a8bf45227d614292e11f7a5d8f0f91d6";

    fn v(text: &str) -> Version {
        Version::parse(text).expect(text)
    }

    /// A release as GitHub's API lists it, with the MSI of `version`.
    fn release(tag: &str, version: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": format!("vexdesk-{version}-x86_64-windows.msi"),
                "size": 6041600,
                "digest": format!("sha256:{DIGEST}"),
            }],
        })
    }

    fn picked(releases: &[serde_json::Value], own: &str) -> Option<Version> {
        let json = serde_json::to_string(releases).unwrap();
        pick(&json, v(own)).unwrap().map(|o| o.version)
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(v("0.10.0") > v("0.9.9"));
        assert!(v("1.0.0") > v("0.99.99"));
        assert_eq!(Version::parse("1.2"), None);
        assert_eq!(Version::parse("1.2.3.4"), None);
        assert_eq!(Version::parse("1.2.x"), None);
        assert_eq!(Version::parse("1.2.+3"), None);
    }

    #[test]
    fn the_highest_newer_viewer_release_is_offered() {
        let list = [
            release("win-v0.9.0", "0.9.0"),
            release("win-v0.10.0", "0.10.0"),
            // Upstream's tags are not the viewer's.
            release("v9.0.0", "9.0.0"),
        ];
        let offer = pick(&serde_json::to_string(&list).unwrap(), v("0.5.0"))
            .unwrap()
            .expect("an offer");
        assert_eq!(
            offer,
            Offer {
                version: v("0.10.0"),
                size: 6041600,
                sha256: DIGEST.into(),
            }
        );
    }

    #[test]
    fn nothing_is_offered_without_a_newer_release() {
        let list = [
            release("win-v0.5.0", "0.5.0"),
            release("win-v0.4.0", "0.4.0"),
        ];
        assert_eq!(picked(&list, "0.5.0"), None);
        assert_eq!(picked(&list, "0.6.0"), None);
        assert_eq!(picked(&[], "0.5.0"), None);
    }

    #[test]
    fn drafts_and_prereleases_are_passed_over() {
        let mut draft = release("win-v0.8.0", "0.8.0");
        draft["draft"] = true.into();
        let mut pre = release("win-v0.7.0", "0.7.0");
        pre["prerelease"] = true.into();
        let list = [draft, pre, release("win-v0.6.0", "0.6.0")];
        assert_eq!(picked(&list, "0.5.0"), Some(v("0.6.0")));
    }

    #[test]
    fn a_release_needs_its_msi_with_a_size_and_a_digest() {
        for broken in [
            (
                "name",
                serde_json::json!("vexdesk-0.6.0-x86_64-windows.zip"),
            ),
            ("size", serde_json::Value::Null),
            ("digest", serde_json::Value::Null),
            ("digest", serde_json::json!("sha512:abc")),
            ("digest", serde_json::json!("sha256:abc")),
        ] {
            let mut r = release("win-v0.6.0", "0.6.0");
            r["assets"][0][broken.0] = broken.1.clone();
            assert_eq!(picked(&[r], "0.5.0"), None, "{broken:?}");
        }
    }

    #[test]
    fn an_answer_that_is_not_a_release_list_is_an_error() {
        // What GitHub says past the rate limit.
        assert!(pick(r#"{"message":"API rate limit exceeded"}"#, v("0.5.0")).is_err());
        assert!(pick("<html>", v("0.5.0")).is_err());
    }

    #[test]
    fn a_build_without_a_version_does_not_check() {
        assert_eq!(own_version(None), None);
        assert_eq!(own_version(Some("")), None);
        assert_eq!(own_version(Some("0.5.0")), Some(v("0.5.0")));
    }

    #[test]
    fn a_download_must_match_the_size_and_digest() {
        let offer = Offer {
            version: v("0.6.0"),
            size: 3,
            sha256: DIGEST.into(),
        };
        assert!(verify(&offer, 3, DIGEST).is_ok());
        assert!(verify(&offer, 3, &DIGEST.to_uppercase()).is_ok());
        assert!(verify(&offer, 2, DIGEST).is_err());
        assert!(verify(&offer, 3, &"0".repeat(64)).is_err());
    }

    #[test]
    fn only_the_exe_the_msi_installed_updates_itself() {
        let programs = [PathBuf::from("Program Files")];
        let installed = programs[0].join("VexDesk").join("vexdesk.exe");
        assert!(installed_by_msi(&installed, &programs));
        let cased = programs[0].join("vexdesk").join("VexDesk.exe");
        assert!(installed_by_msi(&cased, &programs));
        let built = PathBuf::from("target").join("release").join("vexdesk.exe");
        assert!(!installed_by_msi(&built, &programs));
        assert!(!installed_by_msi(&installed, &[]));
    }

    #[test]
    fn a_download_starts_only_once_the_user_confirms() {
        let offer = Offer {
            version: v("0.6.0"),
            size: 3,
            sha256: DIGEST.into(),
        };
        let mut state = State::Offered(offer.clone());
        assert_eq!(state.confirm(), None);
        state.ask();
        state.cancel();
        assert!(matches!(state, State::Offered(_)));
        state.ask();
        assert_eq!(state.confirm(), Some(offer.clone()));
        // A second click while it downloads does nothing.
        state.ask();
        assert_eq!(state.confirm(), None);
        state.progress(40);
        assert!(matches!(state, State::Downloading(_, 40)));
        state.failed("offline".into());
        // The button tries again.
        state.ask();
        assert_eq!(state.confirm(), Some(offer));
    }

    #[test]
    fn the_relaunch_keeps_clipboard_sharing_off() {
        assert!(helper_line(false).ends_with(r#""%VEXDESK_EXE%" --no-clipboard"#));
        assert!(helper_line(true).ends_with(r#""%VEXDESK_EXE%""#));
    }

    #[cfg(windows)]
    #[test]
    fn cng_hashes_with_sha_256() {
        assert_eq!(
            sha256(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
