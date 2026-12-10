use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nexory_core::{Result, atomic_write};
use semver::Version;
use serde::{Deserialize, Serialize};
use url::Url;
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS,
    BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash,
    BCryptFinishHash, BCryptHashData, BCryptOpenAlgorithmProvider,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::catalog::Internet;
use crate::events::{AppEvent, EventSink};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CACHE_AGE: u64 = 12 * 60 * 60;
// Room for the release's asset names, download URLs and digests.
const CACHE_LIMIT: u64 = 16 * 1024;
const REPO: &str = "/NexoryDevelopments/nexory-clipping/releases/";

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Status {
    UpToDate,
    Available {
        #[serde(skip)]
        url: String,
        /// The release's `SHA256SUMS.txt` asset, when published.
        #[serde(skip)]
        checksum_url: Option<String>,
        /// GitHub's SHA-256 digest of the Inno Setup `-setup.exe` installer asset, when published.
        #[serde(skip)]
        expected_sha256: Option<String>,
    },
}

#[derive(Serialize)]
pub struct BuildInfo {
    pub version: &'static str,
    pub update: Option<Status>,
}

#[derive(Default)]
pub struct State(OnceLock<Status>);

impl State {
    pub fn info(&self) -> BuildInfo {
        BuildInfo {
            version: VERSION,
            update: self.0.get().cloned(),
        }
    }

    pub fn open_release(&self) -> Result<()> {
        let Some(Status::Available { url, .. }) = self.0.get() else {
            return Err("No new release is available.".into());
        };
        crate::native::open_https_url(url)
    }
}

pub fn start(sink: Arc<dyn EventSink>, state: Arc<State>, cache_path: PathBuf) {
    std::thread::spawn(move || {
        if let Some(status) = check(&cache_path, || {
            fetch().inspect_err(|_| {
                crate::service::log_issues(&*sink, crate::diagnostics::Issue::Update, 1)
            })
        }) {
            let _ = state.0.set(status.clone());
            sink.emit(AppEvent::UpdateStatus(status));
        }
    });
}

#[derive(Deserialize, Serialize)]
struct Release {
    tag_name: String,
    html_url: String,
    // Absent from caches written before 1.0.0.
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize, Serialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    /// GitHub's `sha256:<hex>` asset digest.
    #[serde(default)]
    digest: Option<String>,
}

/// `raw` as an HTTPS `github.com` URL under this repository's releases path `{REPO}{kind}/…`.
fn release_url(raw: &str, kind: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let prefix = format!("{REPO}{kind}/");
    let path = url.path();
    (url.scheme() == "https"
        && url.host_str() == Some("github.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && path
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
        && path.len() > prefix.len())
    .then_some(url)
}

impl Release {
    fn status(&self, current: &Version) -> Option<Status> {
        let latest = Version::parse(self.tag_name.trim_start_matches(['v', 'V'])).ok()?;
        let url = release_url(&self.html_url, "tag")?;
        if !latest.cmp_precedence(current).is_gt() {
            return Some(Status::UpToDate);
        }
        let asset = |matches: &dyn Fn(&str) -> bool| {
            self.assets.iter().find(|asset| {
                matches(&asset.name.to_ascii_lowercase())
                    && release_url(&asset.browser_download_url, "download").is_some()
            })
        };
        Some(Status::Available {
            url: url.into(),
            checksum_url: asset(&|name| name == "sha256sums.txt" || name == "sha256sums")
                .map(|asset| asset.browser_download_url.clone()),
            expected_sha256: asset(&|name| name.ends_with("-setup.exe"))
                .and_then(|asset| asset.digest.as_deref()?.strip_prefix("sha256:"))
                .filter(|hex| is_sha256_hex(hex))
                .map(str::to_ascii_lowercase),
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Cache {
    #[serde(flatten)]
    release: Release,
    last_checked: u64,
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn read_cache(path: &Path) -> Option<Cache> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(CACHE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > CACHE_LIMIT as usize {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn check(path: &Path, fetch: impl FnOnce() -> Result<Release>) -> Option<Status> {
    let current = Version::parse(VERSION).ok()?;
    let cached = read_cache(path).and_then(|cache| {
        Some((
            timestamp().checked_sub(cache.last_checked)?,
            cache.release.status(&current)?,
        ))
    });
    if let Some((age, status)) = &cached
        && *age < CACHE_AGE
    {
        return Some(status.clone());
    }
    if let Ok(release) = fetch()
        && let Some(status) = release.status(&current)
    {
        let cache = Cache {
            release,
            last_checked: timestamp(),
        };
        if let Ok(bytes) = serde_json::to_vec(&cache)
            && bytes.len() <= CACHE_LIMIT as usize
            && let Err(error) = atomic_write(path, &bytes)
        {
            eprintln!("Update cache: {error}");
        }
        return Some(status);
    }
    cached.map(|(_, status)| status)
}

fn fetch() -> Result<Release> {
    let started = Instant::now();
    const TIMEOUT_MS: i32 = 2000;
    const MAX_BODY_BYTES: usize = 512 * 1024;
    // Internet guards close the request, connection and session in reverse order.
    unsafe {
        let session = Internet::new(WinHttpOpen(
            w!("Nexory Clipping"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            0,
        ))?;
        WinHttpSetTimeouts(session.0, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS, TIMEOUT_MS)?;
        let connection = Internet::new(WinHttpConnect(session.0, w!("api.github.com"), 443, 0))?;
        let request = Internet::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            w!("/repos/NexoryDevelopments/nexory-clipping/releases/latest"),
            None,
            None,
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let disabled =
            WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disabled.to_ne_bytes()),
        )?;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT,
            Some(&TIMEOUT_MS.to_ne_bytes()),
        )?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
        let mut status = 0u32;
        let mut size = size_of_val(&status) as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            None,
            Some((&raw mut status).cast()),
            &mut size,
            std::ptr::null_mut(),
        )?;
        if status != 200 {
            return Err(format!("GitHub returned HTTP {status}").into());
        }
        let mut body = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if started.elapsed() >= Duration::from_secs(6) {
                return Err("GitHub release request timed out.".into());
            }
            let mut read = 0;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut read,
            )?;
            if read == 0 {
                return Ok(serde_json::from_slice(&body)?);
            }
            if body.len() + read as usize > MAX_BODY_BYTES {
                return Err("GitHub release response is too large.".into());
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }
    }
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

struct Algorithm(BCRYPT_ALG_HANDLE);

impl Drop for Algorithm {
    fn drop(&mut self) {
        // SAFETY: The handle came from BCryptOpenAlgorithmProvider and is closed once.
        let _ = unsafe { BCryptCloseAlgorithmProvider(self.0, 0) };
    }
}

struct Hash(BCRYPT_HASH_HANDLE);

impl Drop for Hash {
    fn drop(&mut self) {
        // SAFETY: The handle came from BCryptCreateHash and is destroyed once.
        let _ = unsafe { BCryptDestroyHash(self.0) };
    }
}

/// Windows CNG SHA-256. Field order destroys the hash before closing its provider.
struct Sha256 {
    hash: Hash,
    _algorithm: Algorithm,
}

impl Sha256 {
    fn new() -> Result<Self> {
        let mut algorithm = BCRYPT_ALG_HANDLE::default();
        // SAFETY: Out-pointers are valid; the handles are owned by the guards right after.
        unsafe {
            BCryptOpenAlgorithmProvider(
                &mut algorithm,
                BCRYPT_SHA256_ALGORITHM,
                PCWSTR::null(),
                BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
            )
            .ok()?;
            let algorithm = Algorithm(algorithm);
            let mut hash = BCRYPT_HASH_HANDLE::default();
            BCryptCreateHash(algorithm.0, &mut hash, None, None, 0).ok()?;
            Ok(Self {
                hash: Hash(hash),
                _algorithm: algorithm,
            })
        }
    }

    fn update(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(1 << 30) {
            // SAFETY: The hash handle is live and `chunk` outlives the call.
            unsafe { BCryptHashData(self.hash.0, chunk, 0) }.ok()?;
        }
        Ok(())
    }

    fn finish(self) -> Result<String> {
        let mut digest = [0u8; 32];
        // SAFETY: SHA-256 produces exactly 32 bytes into the live hash's output buffer.
        unsafe { BCryptFinishHash(self.hash.0, &mut digest, 0) }.ok()?;
        Ok(crate::upload::hex(&digest))
    }
}

/// Lowercase hex SHA-256 of `data`.
pub fn sha256_bytes(data: &[u8]) -> Result<String> {
    let mut hash = Sha256::new()?;
    hash.update(data)?;
    hash.finish()
}

/// Lowercase hex SHA-256 of the file at `path`, streamed in 64 KiB chunks.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new()?;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            return hash.finish();
        }
        hash.update(&chunk[..read])?;
    }
}

/// `(lowercase hash, file name)` pairs from `sha256sum` output (`<hex>  <name>` or
/// `<hex> *<name>`). Comments, blank lines and malformed lines are skipped.
pub fn parse_sha256sums(manifest: &str) -> Vec<(String, String)> {
    manifest
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with('#') {
                return None;
            }
            let (hash, rest) = line.split_at_checked(64)?;
            let name = rest.strip_prefix([' ', '\t'])?.trim_start();
            let name = name.strip_prefix('*').unwrap_or(name);
            (is_sha256_hex(hash) && !name.is_empty())
                .then(|| (hash.to_ascii_lowercase(), name.to_owned()))
        })
        .collect()
}

/// Fails unless the file's SHA-256 equals `expected_hex` (64 hex digits, any case).
pub fn verify_sha256(path: &Path, expected_hex: &str) -> Result<()> {
    if !is_sha256_hex(expected_hex) {
        return Err("The expected SHA-256 checksum is not 64 hex digits.".into());
    }
    let actual = sha256_file(path)?;
    // Constant-time: every byte is compared regardless of where the first mismatch is.
    let difference = actual
        .bytes()
        .zip(expected_hex.bytes())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b.to_ascii_lowercase()));
    if difference != 0 {
        return Err(format!(
            "SHA-256 mismatch for the downloaded file: expected {}, got {actual}.",
            expected_hex.to_ascii_lowercase()
        )
        .into());
    }
    Ok(())
}

/// Verifies `file_path` against the `filename` entry of a `SHA256SUMS` manifest.
pub fn verify_manifest_entry(manifest: &str, filename: &str, file_path: &Path) -> Result<()> {
    let entries = parse_sha256sums(manifest);
    let mut hashes = entries
        .iter()
        .filter(|(_, name)| name.eq_ignore_ascii_case(filename))
        .map(|(hash, _)| hash);
    let Some(expected) = hashes.next() else {
        return Err(format!("SHA256SUMS has no entry for {filename}.").into());
    };
    if hashes.any(|hash| hash != expected) {
        return Err(format!("SHA256SUMS lists conflicting checksums for {filename}.").into());
    }
    verify_sha256(file_path, expected)
}

/// Fails unless `path` carries a valid Authenticode signature chaining to a trusted root.
///
/// Revocation is checked for the whole chain (`WTD_REVOKE_WHOLECHAIN`), so Windows may fetch
/// CRLs or OCSP responses online; when revocation status cannot be obtained the check fails.
/// The signer's identity is not compared here.
pub fn verify_authenticode(path: &Path) -> Result<()> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Security::WinTrust::*;

    let wide = HSTRING::from(path.as_os_str());
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data`, `file` and `wide` outlive both calls; the second call releases the
    // state the first allocated.
    let status = unsafe {
        let status = WinVerifyTrust(HWND::default(), &mut action, (&raw mut data).cast());
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(HWND::default(), &mut action, (&raw mut data).cast());
        status
    };
    if status != 0 {
        let error = windows::core::Error::from_hresult(windows::core::HRESULT(status));
        return Err(format!("The file is not validly signed: {}", error.message()).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_release_is_compared_with_the_running_version() {
        let mut release = Release {
            tag_name: "v1.10.0".into(),
            html_url: "https://github.com/NexoryDevelopments/nexory-clipping/releases/tag/v1.10.0"
                .into(),
            assets: Vec::new(),
        };
        for (running, newer) in [
            ("1.9.0", true),
            ("1.10.0-rc.1", true),
            ("1.10.0+build", false),
            ("1.11.0", false),
        ] {
            let status = release.status(&Version::parse(running).unwrap()).unwrap();
            assert_eq!(matches!(status, Status::Available { .. }), newer);
        }
        release.html_url = release.html_url.replace("github.com", "example.com");
        assert!(release.status(&Version::parse("1.9.0").unwrap()).is_none());
    }

    #[test]
    fn update_cache_skips_fetch_until_expired() {
        let path = nexory_core::unique_path(&std::env::temp_dir(), "nexory-update-check", "json");
        let release = || Release {
            tag_name: format!("v{VERSION}"),
            html_url: format!(
                "https://github.com/NexoryDevelopments/nexory-clipping/releases/tag/v{VERSION}"
            ),
            assets: Vec::new(),
        };
        assert!(check(&path, || Err("offline".into())).is_none());
        assert!(matches!(
            check(&path, || Ok(release())),
            Some(Status::UpToDate)
        ));
        assert!(matches!(
            check(&path, || panic!("fresh cache fetched")),
            Some(Status::UpToDate)
        ));
        let expired = Cache {
            release: release(),
            last_checked: timestamp() - CACHE_AGE,
        };
        std::fs::write(&path, serde_json::to_vec(&expired).unwrap()).unwrap();
        let fetched = std::cell::Cell::new(false);
        assert!(matches!(
            check(&path, || {
                fetched.set(true);
                Err("offline".into())
            }),
            Some(Status::UpToDate)
        ));
        assert!(fetched.get());
        std::fs::remove_file(path).unwrap();
    }

    fn temp_file(contents: &[u8], extension: &str) -> PathBuf {
        let path = nexory_core::unique_path(&std::env::temp_dir(), "nexory-verify", extension);
        std::fs::write(&path, contents).unwrap();
        path
    }

    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(sha256_bytes(b"").unwrap(), EMPTY);
        assert_eq!(sha256_bytes(b"abc").unwrap(), ABC);
        let big = vec![7u8; 200_000];
        let path = temp_file(&big, "bin");
        assert_eq!(sha256_file(&path).unwrap(), sha256_bytes(&big).unwrap());
        std::fs::remove_file(&path).unwrap();
        let path = temp_file(b"abc", "bin");
        assert_eq!(sha256_file(&path).unwrap(), ABC);
        verify_sha256(&path, &ABC.to_ascii_uppercase()).unwrap();
        assert!(
            verify_sha256(&path, EMPTY)
                .unwrap_err()
                .to_string()
                .contains("mismatch")
        );
        assert!(verify_sha256(&path, "abc").is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn manifest_entries_verify_files() {
        let manifest = format!(
            "# Nexory Clipping 1.0.0\n\n{ABC}  Nexory-Clipping-1.0.0-x64-setup.exe\n\
             {} *Nexory Clipping.exe\r\n\
             {ABC}0  too-long.exe\nxyz  bad.exe\n{}  not-hex.exe\n{EMPTY}\n{EMPTY}joined.exe\n",
            EMPTY.to_ascii_uppercase(),
            "g".repeat(64)
        );
        assert_eq!(
            parse_sha256sums(&manifest),
            [
                (
                    ABC.to_owned(),
                    "Nexory-Clipping-1.0.0-x64-setup.exe".to_owned()
                ),
                (EMPTY.to_owned(), "Nexory Clipping.exe".to_owned()),
            ]
        );
        let path = temp_file(b"abc", "exe");
        verify_manifest_entry(&manifest, "Nexory-Clipping-1.0.0-x64-setup.exe", &path).unwrap();
        let tampered = verify_manifest_entry(&manifest, "Nexory Clipping.exe", &path);
        assert!(tampered.unwrap_err().to_string().contains("mismatch"));
        let missing = verify_manifest_entry(&manifest, "other.exe", &path);
        assert!(missing.unwrap_err().to_string().contains("no entry"));
        assert!(verify_manifest_entry(&manifest, "too-long.exe", &path).is_err());
        let conflict = format!("{ABC}  a.exe\n{EMPTY}  a.exe\n");
        assert!(verify_manifest_entry(&conflict, "a.exe", &path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn authenticode_rejects_unsigned_files() {
        let path = temp_file(b"MZ unsigned test binary", "exe");
        assert!(verify_authenticode(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(verify_authenticode(&path).is_err());
    }

    #[test]
    fn release_assets_are_optional_and_validated() {
        let old = r#"{"tag_name":"v9.0.0","html_url":"https://github.com/NexoryDevelopments/nexory-clipping/releases/tag/v9.0.0","last_checked":1}"#;
        let cache: Cache = serde_json::from_str(old).unwrap();
        assert!(cache.release.assets.is_empty());
        let Some(Status::Available {
            checksum_url: None,
            expected_sha256: None,
            ..
        }) = cache.release.status(&Version::parse("1.0.0").unwrap())
        else {
            panic!("old cache must still report the release");
        };
        let download =
            "https://github.com/NexoryDevelopments/nexory-clipping/releases/download/v9.0.0";
        let release: Release = serde_json::from_value(serde_json::json!({
            "tag_name": "v9.0.0",
            "html_url": "https://github.com/NexoryDevelopments/nexory-clipping/releases/tag/v9.0.0",
            "assets": [
                {"name": "evil-setup.exe", "browser_download_url": "https://example.com/x-setup.exe", "digest": format!("sha256:{EMPTY}")},
                {"name": "Nexory-Clipping-9.0.0-x64-setup.exe", "browser_download_url": format!("{download}/Nexory-Clipping-9.0.0-x64-setup.exe"), "digest": format!("sha256:{}", ABC.to_ascii_uppercase()), "size": 5},
                {"name": "SHA256SUMS.txt", "browser_download_url": format!("{download}/SHA256SUMS.txt")}
            ]
        }))
        .unwrap();
        let Some(Status::Available {
            checksum_url,
            expected_sha256,
            ..
        }) = release.status(&Version::parse("1.0.0").unwrap())
        else {
            panic!("newer release must be available");
        };
        assert_eq!(checksum_url.unwrap(), format!("{download}/SHA256SUMS.txt"));
        assert_eq!(expected_sha256.unwrap(), ABC);
        let status = release.status(&Version::parse("1.0.0").unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::json!({"kind": "available"})
        );
    }
}
