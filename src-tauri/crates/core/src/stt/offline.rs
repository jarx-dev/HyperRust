//! Offline speech recognition for when the cloud fails: Telegram's TinyASR
//! (Rust, CPU only). Its models (~30–38 MB per language group) are not in the
//! EXE: they come from the project's Hugging Face repository, which also says
//! when there is a newer one.
//!
//! The repository's `models.json` names a file per language and the lowest
//! library version that reads it; the Hub API adds each file's SHA-256. Both
//! are read at one commit, so a push between two requests cannot mix versions.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::update::write_atomically;

pub const LABEL: &str = "TinyASR";
const REPO_URL: &str = "https://huggingface.co/TelegramMessenger/TinyASR";
const REPO_API_URL: &str = "https://huggingface.co/api/models/TelegramMessenger/TinyASR?blobs=true";
/// Entry of `models.json` with the voice activity detector every model needs.
const VAD: &str = "silero-vad";
const MANIFEST: &str = "installed.json";
const META_TIMEOUT: Duration = Duration::from_secs(20);
/// A download with no data for this long has stalled.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DOWNLOAD: u64 = 200 << 20;
const MAX_UNPACKED: u64 = 400 << 20;
const MAX_THREADS: usize = 4;

#[derive(Deserialize)]
struct Entry {
    languages: Vec<String>,
    model: String,
    version: u32,
}

#[derive(Deserialize)]
struct Repo {
    sha: String,
    siblings: Vec<Sibling>,
}

#[derive(Deserialize)]
struct Sibling {
    rfilename: String,
    lfs: Option<Lfs>,
}

#[derive(Deserialize)]
struct Lfs {
    sha256: String,
    size: u64,
}

/// A gzipped file of the repository, pinned by commit and content.
#[derive(Debug, Clone, PartialEq)]
struct RemoteFile {
    url: String,
    sha256: String,
    size: u64,
}

/// The model the repository offers for a language right now.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    languages: Vec<String>,
    asr: RemoteFile,
    vad: RemoteFile,
    /// The repository has an even newer model that only a newer library
    /// (that is, a newer HyperRust) can read.
    pub needs_newer_app: bool,
}

impl Release {
    pub fn is_installed(&self, installed: &Installed) -> bool {
        self.asr.sha256 == installed.asr && self.vad.sha256 == installed.vad
    }

    /// Identifies this version, to announce it once.
    pub fn id(&self) -> String {
        format!("{}-{}", self.asr.sha256, self.vad.sha256)
    }
}

/// What is on disk; written last, so it never names a missing file. Files are
/// named after the SHA-256 of their download.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Installed {
    languages: Vec<String>,
    asr: String,
    vad: String,
}

/// An installed model with the language to recognize.
#[derive(Debug, Clone, PartialEq)]
pub struct OfflineModel {
    pub asr: PathBuf,
    pub vad: PathBuf,
    /// The model's own code of the language (`en-US` for `en`).
    pub language: String,
}

/// Part of a language code before the region or script, lowercase.
fn base(code: &str) -> String {
    code.split(['-', '_']).next().unwrap_or_default().trim().to_lowercase()
}

/// The code in `languages` for `wanted`: the same one, else the first variant of its language.
fn variant<'a>(languages: &'a [String], wanted: &str) -> Option<&'a str> {
    let same = |c: &&String| c.replace('_', "-").eq_ignore_ascii_case(&wanted.trim().replace('_', "-"));
    let found = languages.iter().find(same);
    found.or_else(|| languages.iter().find(|c| base(c) == base(wanted))).map(String::as_str)
}

/// The entry to use for `language`, by the rule of the project's INTEGRATION.md:
/// the highest version this library reads, then the one with more variants of the language.
fn best<'a>(entries: &'a [Entry], language: &str, library: u32) -> Option<&'a Entry> {
    let wanted = base(language);
    let variants = |e: &Entry| e.languages.iter().filter(|c| *c == language || base(c) == wanted).count();
    let mut best: Option<&Entry> = None;
    for e in entries.iter().filter(|e| e.version <= library && variants(e) > 0) {
        if best.is_none_or(|b| (e.version, variants(e)) > (b.version, variants(b))) {
            best = Some(e);
        }
    }
    best
}

fn remote_file(repo: &Repo, entry: &Entry) -> Result<RemoteFile> {
    let bad = |what: &str| Error::InvalidResponse(format!("TinyASR: {what}: {}", entry.model));
    let path = entry.model.strip_prefix(&format!("{REPO_URL}/resolve/main/")).ok_or_else(|| bad("URL"))?;
    let lfs = repo.siblings.iter().find(|s| s.rfilename == path).and_then(|s| s.lfs.as_ref()).ok_or_else(|| bad("SHA-256"))?;
    // The hash becomes a file name.
    if lfs.sha256.len() != 64 || !lfs.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad("SHA-256"));
    }
    if lfs.size > MAX_DOWNLOAD {
        return Err(bad("size"));
    }
    Ok(RemoteFile { url: format!("{REPO_URL}/resolve/{}/{path}", repo.sha), sha256: lfs.sha256.to_lowercase(), size: lfs.size })
}

fn resolve(repo: &Repo, entries: &[Entry], language: &str, library: u32) -> Result<Option<Release>> {
    let Some(asr) = best(entries, language, library) else {
        return Ok(None);
    };
    let vad = entries
        .iter()
        .filter(|e| e.version <= library && e.languages.iter().any(|l| l == VAD))
        .max_by_key(|e| e.version)
        .ok_or_else(|| Error::InvalidResponse(format!("TinyASR: {VAD}")))?;
    let newest = best(entries, language, u32::MAX).map_or(0, |e| e.version);
    Ok(Some(Release {
        languages: asr.languages.clone(),
        asr: remote_file(repo, asr)?,
        vad: remote_file(repo, vad)?,
        needs_newer_app: newest > asr.version,
    }))
}

async fn get_json<T: serde::de::DeserializeOwned>(client: &Client, url: &str) -> Result<T> {
    let resp = client.get(url).timeout(META_TIMEOUT).send().await?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        return Err(Error::from_status(status.as_u16(), &body));
    }
    serde_json::from_str(&body).map_err(|e| Error::InvalidResponse(format!("TinyASR: {e}")))
}

/// Ask the repository for the current model of `language`; `None` when TinyASR has none.
pub async fn latest(client: &Client, language: &str) -> Result<Option<Release>> {
    let repo: Repo = get_json(client, REPO_API_URL).await?;
    if repo.sha.is_empty() || !repo.sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidResponse("TinyASR: commit".into()));
    }
    let entries: Vec<Entry> = get_json(client, &format!("{REPO_URL}/resolve/{}/models.json", repo.sha)).await?;
    resolve(&repo, &entries, language, tinyasr::version())
}

fn file(dir: &Path, sha256: &str) -> PathBuf {
    dir.join(format!("{sha256}.bin"))
}

/// The installed model, if its files are still there.
pub fn installed(dir: &Path) -> Option<Installed> {
    let json = std::fs::read(dir.join(MANIFEST)).ok()?;
    let i: Installed = serde_json::from_slice(&json).ok()?;
    (file(dir, &i.asr).is_file() && file(dir, &i.vad).is_file()).then_some(i)
}

impl Installed {
    /// This model set to recognize `language`, when it knows it.
    pub fn model(&self, dir: &Path, language: &str) -> Option<OfflineModel> {
        let language = variant(&self.languages, language)?.to_string();
        Some(OfflineModel { asr: file(dir, &self.asr), vad: file(dir, &self.vad), language })
    }
}

/// Download what `release` needs, check that it loads and make it the
/// installed model. The previous one works until then. The download stands
/// still while `busy` says so, to leave the network to a dictation.
pub async fn install(client: &Client, dir: &Path, release: &Release, busy: impl Fn() -> bool) -> Result<Installed> {
    let io = |e: std::io::Error| Error::Other(format!("{}: {e}", dir.display()));
    std::fs::create_dir_all(dir).map_err(io)?;
    for f in [&release.vad, &release.asr] {
        let target = file(dir, &f.sha256);
        if target.is_file() {
            continue;
        }
        let packed = download(client, f, &busy).await?;
        blocking(move || write_atomically(&target, &unpack(&packed)?)).await?.map_err(io)?;
    }
    let new = Installed { languages: release.languages.clone(), asr: release.asr.sha256.clone(), vad: release.vad.sha256.clone() };
    let (asr, vad) = (file(dir, &new.asr), file(dir, &new.vad));
    let loads = {
        let (asr, vad) = (asr.clone(), vad.clone());
        blocking(move || tinyasr::Models::load_file(asr, vad).map(|_| ())).await?
    };
    if let Err(e) = loads {
        // The model in use may share a file with the broken one.
        let keep = installed(dir).map_or(Vec::new(), |i| vec![file(dir, &i.asr), file(dir, &i.vad)]);
        remove_others(dir, &keep);
        return Err(Error::Other(format!("TinyASR: {e}")));
    }
    let json = serde_json::to_vec_pretty(&new).expect("manifest serialize");
    write_atomically(&dir.join(MANIFEST), &json).map_err(io)?;
    remove_others(dir, &[asr, vad]);
    Ok(new)
}

/// Delete models no longer in use. One a dictation is reading stays until the next install.
fn remove_others(dir: &Path, keep: &[PathBuf]) {
    for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        let ours = path.extension().is_some_and(|x| x == "bin" || x == "part");
        if ours && !keep.contains(&path) {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn download(client: &Client, f: &RemoteFile, busy: &impl Fn() -> bool) -> Result<Vec<u8>> {
    let stalled = |_| Error::Timeout(STALL_TIMEOUT);
    let mut resp = tokio::time::timeout(STALL_TIMEOUT, client.get(&f.url).send()).await.map_err(stalled)??;
    if !resp.status().is_success() {
        return Err(Error::from_status(resp.status().as_u16(), ""));
    }
    let mut bytes = Vec::with_capacity(f.size as usize);
    while let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, resp.chunk()).await.map_err(stalled)?? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > f.size {
            break;
        }
        while busy() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    let sha256: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if sha256 != f.sha256 {
        return Err(Error::InvalidResponse(format!("TinyASR: SHA-256 {sha256} ≠ {}", f.sha256)));
    }
    Ok(bytes)
}

fn unpack(packed: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(packed).take(MAX_UNPACKED + 1).read_to_end(&mut out)?;
    if out.len() as u64 > MAX_UNPACKED {
        return Err(std::io::Error::other("TinyASR: size"));
    }
    Ok(out)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Error::Other(format!("TinyASR: {e}")))
}

/// Recognize a whole recording (16 kHz mono) on this computer. The model is
/// loaded for the call only (~0.25 s), so it takes no memory between failures.
pub async fn transcribe(model: &OfflineModel, pcm: &[i16], phrases: &[String]) -> Result<String> {
    let (model, pcm, phrases) = (model.clone(), crate::audio::i16_to_f32(pcm), phrases.to_vec());
    blocking(move || recognize(&model, &pcm, &phrases)).await?.map_err(|e| Error::Other(format!("TinyASR: {e}")))
}

fn recognize(model: &OfflineModel, pcm: &[f32], phrases: &[String]) -> std::result::Result<String, String> {
    let mut models = tinyasr::Models::load_file(&model.asr, &model.vad)?;
    models.set_threads(std::thread::available_parallelism().map_or(1, |n| n.get()).min(MAX_THREADS));
    let mut t = tinyasr::Transcription::new(&models, &model.language, tinyasr::DEFAULT_BEAM)?;
    let phrases: Vec<&str> = phrases.iter().map(String::as_str).collect();
    t.set_context_phrases(&phrases, tinyasr::DEFAULT_CONTEXT_SCORE);
    t.push(pcm);
    t.finish();
    let mut text = String::new();
    for word in t.by_ref().flatten() {
        if !text.is_empty() && !word.join {
            text.push(' ');
        }
        text.push_str(&word.text);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(languages: &[&str], path: &str, version: u32) -> Entry {
        Entry {
            languages: languages.iter().map(|s| s.to_string()).collect(),
            model: format!("{REPO_URL}/resolve/main/{path}"),
            version,
        }
    }

    fn repo(files: &[(&str, char)]) -> Repo {
        let siblings = files
            .iter()
            .map(|(name, c)| Sibling {
                rfilename: name.to_string(),
                lfs: Some(Lfs { sha256: c.to_string().repeat(64), size: 10 }),
            })
            .collect();
        Repo { sha: "abc123".into(), siblings }
    }

    fn catalog() -> (Repo, Vec<Entry>) {
        (
            repo(&[("vad.gz", 'a'), ("pl.gz", 'b'), ("en-ru.gz", 'c'), ("en.gz", 'd'), ("pl2.gz", 'e')]),
            vec![
                entry(&[VAD], "vad.gz", 10),
                entry(&["pl", "cs"], "pl.gz", 10),
                entry(&["en", "ru"], "en-ru.gz", 10),
                entry(&["en-US", "en-GB"], "en.gz", 11),
                entry(&["pl"], "pl2.gz", 12),
            ],
        )
    }

    #[test]
    fn picks_the_newest_model_this_library_reads() {
        let (repo, entries) = catalog();
        let pl = resolve(&repo, &entries, "pl", 11).unwrap().unwrap();
        assert_eq!(pl.asr.url, format!("{REPO_URL}/resolve/abc123/pl.gz"));
        assert!(pl.needs_newer_app);
        let pl = resolve(&repo, &entries, "pl", 12).unwrap().unwrap();
        assert!(pl.asr.url.ends_with("/pl2.gz") && !pl.needs_newer_app);
        assert!(resolve(&repo, &entries, "en", 10).unwrap().unwrap().asr.url.ends_with("/en-ru.gz"));
        assert!(resolve(&repo, &entries, "en", 11).unwrap().unwrap().asr.url.ends_with("/en.gz"));
        assert_eq!(resolve(&repo, &entries, "xx", 11).unwrap(), None);
    }

    #[test]
    fn a_changed_file_is_an_update() {
        let (mut repo, entries) = catalog();
        let old = resolve(&repo, &entries, "pl", 11).unwrap().unwrap();
        let installed = Installed { languages: old.languages.clone(), asr: old.asr.sha256.clone(), vad: old.vad.sha256.clone() };
        assert!(old.is_installed(&installed));
        repo.siblings[1].lfs.as_mut().unwrap().sha256 = "f".repeat(64);
        let new = resolve(&repo, &entries, "pl", 11).unwrap().unwrap();
        assert!(!new.is_installed(&installed) && new.id() != old.id());
    }

    #[test]
    fn rejects_foreign_urls_and_odd_hashes() {
        let (mut repo, mut entries) = catalog();
        repo.siblings[1].lfs.as_mut().unwrap().sha256 = format!("../{}", "b".repeat(61));
        assert!(resolve(&repo, &entries, "pl", 11).is_err());
        entries[1].model = "https://example.com/pl.gz".into();
        assert!(resolve(&repo, &entries, "pl", 11).is_err());
    }

    #[test]
    fn an_installed_model_answers_for_its_languages() {
        let i = Installed { languages: vec!["en-US".into(), "en-GB".into(), "uz-Cyrl".into()], asr: "a".into(), vad: "b".into() };
        let code = |l: &str| i.model(Path::new("x"), l).map(|m| m.language);
        assert_eq!(code("en").as_deref(), Some("en-US"));
        assert_eq!(code("EN_gb").as_deref(), Some("en-GB"));
        assert_eq!(code("pl"), None);
        assert_eq!(code(""), None);
    }
}
