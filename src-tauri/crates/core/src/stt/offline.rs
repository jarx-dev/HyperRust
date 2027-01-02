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

use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::update::{sha256_hex, write_atomically};

pub const LABEL: &str = "TinyASR";
const REPO_URL: &str = "https://huggingface.co/TelegramMessenger/TinyASR";
const REPO_API_URL: &str = "https://huggingface.co/api/models/TelegramMessenger/TinyASR?blobs=true";
/// Entry of `models.json` with the voice activity detector every model needs.
const VAD: &str = "silero-vad";
const MANIFEST: &str = "tinyasr.json";
/// Start of every model file's name; [`cleanup`] touches nothing else.
const FILE_PREFIX: &str = "tinyasr-";
/// A download with no data for this long has stalled.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_METADATA: u64 = 4 << 20;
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

/// What the repository has for a language right now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Offer {
    /// The newest model this library reads.
    pub release: Option<Release>,
    /// There is a newer (or the only) model that needs a newer library, that
    /// is, a newer HyperRust.
    pub needs_newer_app: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// The language it was looked up for.
    language: String,
    asr: RemoteFile,
    vad: RemoteFile,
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
    let variants = |e: &Entry| e.languages.iter().filter(|c| base(c) == wanted).count();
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

fn resolve(repo: &Repo, entries: &[Entry], language: &str, library: u32) -> Result<Offer> {
    let Some(newest) = best(entries, language, u32::MAX) else {
        return Ok(Offer::default());
    };
    let vads = || entries.iter().filter(|e| e.languages.iter().any(|l| l == VAD));
    let Some(newest_vad) = vads().map(|e| e.version).max() else {
        return Err(Error::InvalidResponse(format!("TinyASR: {VAD}")));
    };
    let vad = vads().filter(|e| e.version <= library).max_by_key(|e| e.version);
    let Some((asr, vad)) = best(entries, language, library).zip(vad) else {
        return Ok(Offer { release: None, needs_newer_app: true });
    };
    let release = Release { language: language.to_string(), asr: remote_file(repo, asr)?, vad: remote_file(repo, vad)? };
    Ok(Offer { release: Some(release), needs_newer_app: newest.version > asr.version || newest_vad > vad.version })
}

/// Whether a download may go on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Gate {
    Go,
    /// A dictation runs: leave it the network.
    Wait,
    /// The model is no longer wanted.
    Stop,
}

/// Wait until `gate` lets the download go on.
async fn pass(gate: &impl Fn() -> Gate) -> Result<()> {
    loop {
        match gate() {
            Gate::Go => return Ok(()),
            Gate::Wait => tokio::time::sleep(Duration::from_millis(200)).await,
            Gate::Stop => return Err(Error::Cancelled),
        }
    }
}

/// GET with at most `max` bytes of body, read as `gate` allows.
async fn fetch(client: &Client, url: &str, max: u64, gate: &impl Fn() -> Gate) -> Result<Vec<u8>> {
    let stalled = |_| Error::Timeout(STALL_TIMEOUT);
    pass(gate).await?;
    let mut resp: Response = tokio::time::timeout(STALL_TIMEOUT, client.get(url).send()).await.map_err(stalled)??;
    let status = resp.status();
    if !status.is_success() {
        // Not `from_status`: a refusal here is not about the user's API key.
        return Err(Error::Http { status: status.as_u16(), message: "Hugging Face".into() });
    }
    let mut bytes = Vec::new();
    loop {
        pass(gate).await?;
        let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, resp.chunk()).await.map_err(stalled)?? else {
            return Ok(bytes);
        };
        if (bytes.len() + chunk.len()) as u64 > max {
            return Err(Error::InvalidResponse(format!("TinyASR: > {max} B")));
        }
        bytes.extend_from_slice(&chunk);
    }
}

async fn get_json<T: serde::de::DeserializeOwned>(client: &Client, url: &str) -> Result<T> {
    let body = fetch(client, url, MAX_METADATA, &|| Gate::Go).await?;
    serde_json::from_slice(&body).map_err(|e| Error::InvalidResponse(format!("TinyASR: {e}")))
}

/// Ask the repository for the current model of `language`. `client` is
/// [`crate::update::client`], which never leaves HTTPS: the hashes come this way.
pub async fn latest(client: &Client, language: &str) -> Result<Offer> {
    let repo: Repo = get_json(client, REPO_API_URL).await?;
    if repo.sha.is_empty() || !repo.sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidResponse("TinyASR: commit".into()));
    }
    let entries: Vec<Entry> = get_json(client, &format!("{REPO_URL}/resolve/{}/models.json", repo.sha)).await?;
    resolve(&repo, &entries, language, tinyasr::version())
}

fn file(dir: &Path, sha256: &str) -> PathBuf {
    dir.join(format!("{FILE_PREFIX}{sha256}.bin"))
}

/// The installed model, if its files are still there.
pub fn installed(dir: &Path) -> Option<Installed> {
    let json = std::fs::read(dir.join(MANIFEST)).ok()?;
    let i: Installed = serde_json::from_slice(&json).ok()?;
    i.has_files(dir).then_some(i)
}

impl Installed {
    fn has_files(&self, dir: &Path) -> bool {
        file(dir, &self.asr).is_file() && file(dir, &self.vad).is_file()
    }

    /// This model set to recognize `language`, when it knows it and its files are there.
    pub fn model(&self, dir: &Path, language: &str) -> Option<OfflineModel> {
        let language = variant(&self.languages, language)?.to_string();
        self.has_files(dir).then(|| OfflineModel { asr: file(dir, &self.asr), vad: file(dir, &self.vad), language })
    }

    /// Load the model once, to find damaged or swapped files before a dictation needs them.
    pub async fn check(&self, dir: &Path) -> Result<()> {
        let known = self.load_languages(dir).await?;
        match self.languages.iter().find(|l| !known.contains(l)) {
            Some(l) => Err(Error::Other(format!("TinyASR: {l}: {known:?}"))),
            None => Ok(()),
        }
    }

    /// Load the model and return the languages it knows.
    async fn load_languages(&self, dir: &Path) -> Result<Vec<String>> {
        let (asr, vad) = (file(dir, &self.asr), file(dir, &self.vad));
        let languages = blocking(move || {
            tinyasr::Models::load_file(asr, vad).map(|m| m.langs().into_iter().map(String::from).collect())
        });
        languages.await?.map_err(|e| Error::Other(format!("TinyASR: {e}")))
    }
}

/// Download what `release` needs, check that it loads and make it the
/// installed model. The previous one works until then, and its files stay
/// until [`cleanup`]: a dictation may have chosen it and open them only when
/// the cloud fails.
///
/// `current` is the installed model if it loads: its files are not downloaded
/// again. Without it even files already on disk are replaced.
pub async fn install(
    client: &Client,
    dir: &Path,
    release: &Release,
    current: Option<&Installed>,
    gate: impl Fn() -> Gate,
) -> Result<Installed> {
    let io = |e: std::io::Error| Error::Other(format!("{}: {e}", dir.display()));
    std::fs::create_dir_all(dir).map_err(io)?;
    let current = current.filter(|i| i.has_files(dir));
    let in_use = |f: &RemoteFile| current.is_some_and(|i| i.asr == f.sha256 || i.vad == f.sha256);
    let mut added = Vec::new();
    for f in [&release.vad, &release.asr] {
        if in_use(f) {
            continue;
        }
        let packed = download(client, f, &gate).await?;
        let target = file(dir, &f.sha256);
        added.push(target.clone());
        blocking(move || write_atomically(&target, &unpack(&packed)?)).await?.map_err(io)?;
    }
    let mut new = Installed { languages: Vec::new(), asr: release.asr.sha256.clone(), vad: release.vad.sha256.clone() };
    let loaded = new.load_languages(dir).await.and_then(|known| match variant(&known, &release.language) {
        Some(_) => Ok(known),
        None => Err(Error::InvalidResponse(format!("TinyASR: {}: {known:?}", release.language))),
    });
    new.languages = match loaded {
        Ok(known) => known,
        Err(e) => {
            for path in added {
                let _ = std::fs::remove_file(path);
            }
            return Err(e);
        }
    };
    if gate() == Gate::Stop {
        return Err(Error::Cancelled);
    }
    let json = serde_json::to_vec_pretty(&new).expect("manifest serialize");
    write_atomically(&dir.join(MANIFEST), &json).map_err(io)?;
    Ok(new)
}

/// Delete model files the installed model does not use. Only for the start of
/// the app, before any dictation.
pub fn cleanup(dir: &Path) {
    let keep = match std::fs::read(dir.join(MANIFEST)) {
        Ok(json) => match serde_json::from_slice::<Installed>(&json) {
            Ok(i) => vec![file(dir, &i.asr), file(dir, &i.vad)],
            Err(_) => return,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        // Unreadable for now: it may name any of the files.
        Err(_) => return,
    };
    for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        let hash = path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.strip_prefix(FILE_PREFIX));
        let ours = hash.is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            && path.extension().is_some_and(|x| x == "bin" || x == "part");
        if ours && !keep.contains(&path) {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn download(client: &Client, f: &RemoteFile, gate: &impl Fn() -> Gate) -> Result<Vec<u8>> {
    let bytes = fetch(client, &f.url, f.size, gate).await?;
    let sha256 = sha256_hex(&bytes);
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
        let url = |language: &str, library: u32| {
            let offer = resolve(&repo, &entries, language, library).unwrap();
            (offer.release.map(|r| r.asr.url.rsplit('/').next().unwrap().to_string()), offer.needs_newer_app)
        };
        assert_eq!(url("pl", 11), (Some("pl.gz".into()), true));
        assert_eq!(url("pl", 12), (Some("pl2.gz".into()), false));
        assert_eq!(url("en", 10), (Some("en-ru.gz".into()), true));
        assert_eq!(url("en", 11), (Some("en.gz".into()), false));
        assert_eq!(url("xx", 11), (None, false));
        // Only models this library is too old for.
        assert_eq!(url("pl", 9), (None, true));
        let pl = resolve(&repo, &entries, "pl", 11).unwrap().release.unwrap();
        assert_eq!(pl.asr.url, format!("{REPO_URL}/resolve/abc123/pl.gz"));
        // A detector this library is too old for counts too.
        let (repo, mut entries) = catalog();
        entries.push(entry(&[VAD], "vad2.gz", 12));
        assert!(resolve(&repo, &entries, "en", 11).unwrap().needs_newer_app);
    }

    #[tokio::test]
    async fn a_stopped_download_sends_nothing() {
        let client = crate::update::client().unwrap();
        // The port refuses connections, so a request would give a network error.
        let stopped = fetch(&client, "http://127.0.0.1:9/x", 1, &|| Gate::Stop).await;
        assert!(matches!(stopped, Err(Error::Cancelled)));
    }

    #[tokio::test]
    async fn cleanup_deletes_only_unused_model_files() {
        let dir = std::env::temp_dir().join(format!("hyperrust-offline-core-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sha = |c: char| c.to_string().repeat(64);
        let i = Installed { languages: vec!["pl".into()], asr: sha('a'), vad: sha('b') };
        let (old, half) = (file(&dir, &sha('c')), file(&dir, &sha('d')).with_extension("part"));
        let foreign = [dir.join("photo.bin"), dir.join("tinyasr-notes.bin"), dir.join("x.part")];
        for path in [&file(&dir, &i.asr), &file(&dir, &i.vad), &old, &half].into_iter().chain(&foreign) {
            std::fs::write(path, b"x").unwrap();
        }
        std::fs::write(dir.join(MANIFEST), serde_json::to_vec(&i).unwrap()).unwrap();
        cleanup(&dir);
        assert!(!old.exists() && !half.exists());
        assert!(foreign.iter().all(|p| p.exists()));
        // Files that are there but damaged pass until the model is loaded.
        assert!(i.model(&dir, "pl").is_some() && i.check(&dir).await.is_err());
        std::fs::remove_file(file(&dir, &i.vad)).unwrap();
        assert!(i.model(&dir, "pl").is_none() && installed(&dir).is_none());
        // A manifest that cannot be read protects every model file.
        std::fs::write(dir.join(MANIFEST), b"{").unwrap();
        cleanup(&dir);
        assert!(file(&dir, &i.asr).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_changed_file_is_an_update() {
        let (mut repo, entries) = catalog();
        let old = resolve(&repo, &entries, "pl", 11).unwrap().release.unwrap();
        let installed = Installed { languages: vec!["pl".into()], asr: old.asr.sha256.clone(), vad: old.vad.sha256.clone() };
        assert!(old.is_installed(&installed));
        repo.siblings[1].lfs.as_mut().unwrap().sha256 = "f".repeat(64);
        let new = resolve(&repo, &entries, "pl", 11).unwrap().release.unwrap();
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
    fn a_model_answers_for_its_languages() {
        let languages = ["en-US".to_string(), "en-GB".into(), "uz-Cyrl".into()];
        let code = |l: &str| variant(&languages, l);
        assert_eq!(code("en"), Some("en-US"));
        assert_eq!(code("EN_gb"), Some("en-GB"));
        assert_eq!(code("pl"), None);
        assert_eq!(code(""), None);
    }
}
