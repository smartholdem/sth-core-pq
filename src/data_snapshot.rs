//! Author: TechnoL0g
//!
//! First start from a ready database: `sync.bootstrap_data` (default `http://smartholdem.io/download/snapshot/data.tgz`)
//! is a `.tgz` of a stopped node's `data` folder in the current layout (sled `db` / `conf` / `blobs` / `snap.*` +
//! `cold/`). When `db_path` holds no database yet, the archive is downloaded (resumable `.part`, optional
//! `<url>.sha256`), unpacked into a staging folder next to `db_path`, checked, and moved into place with one rename —
//! no legacy snapshot conversion. Any failure leaves `db_path` untouched; the next start resumes the download.

use crate::config::Network;
use crate::error::{Error, Result};
use crate::storage::Storage;
use futures::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_DATA_SNAPSHOT_URL: &str = "http://smartholdem.io/download/snapshot/data.tgz";

fn err(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Sync(format!("data snapshot: {what}: {e}"))
}

/// Download (if needed), unpack and install the data snapshot. The caller has checked that `db_path` holds no chain
/// (missing, or a database at height 0 that is already closed); it is replaced only after a successful unpack.
/// Returns `true` when installed.
pub async fn bootstrap(url: &str, db_path: &Path, download_dir: &Path, quiet: bool) -> Result<bool> {
    let url = url.trim();
    if url.is_empty() {
        return Ok(false);
    }
    tracing::info!(url, target = %db_path.display(), "empty database: installing the ready data snapshot (no legacy conversion)");
    std::fs::create_dir_all(download_dir).map_err(|e| err("create snapshot_dir", e))?;
    let archive = download(url, download_dir, quiet).await?;
    let (db, archive2) = (db_path.to_path_buf(), archive.clone());
    let installed = tokio::task::spawn_blocking(move || install(&archive2, &db, quiet)).await.map_err(|e| err("unpack task", e))?;
    match installed {
        Ok(()) => {
            let _ = std::fs::remove_file(&archive);
            tracing::info!(target = %db_path.display(), "data snapshot installed (archive removed)");
            Ok(true)
        }
        Err(e) => {
            // a broken archive must not be reused on the next start
            let _ = std::fs::remove_file(&archive);
            Err(e)
        }
    }
}

/// The installed database must belong to this network (its block 1 is our genesis).
pub fn check_network(storage: &Storage, network: &Network) -> Result<()> {
    let ok = storage.get_block_by_height(1)?.and_then(|b| b.id).is_some_and(|id| id == network.genesis_block_id);
    if !ok {
        return Err(Error::Sync(format!(
            "data snapshot: the installed database is not a {} database (genesis block mismatch) — delete the data folder, check sync.bootstrap_data",
            network.name
        )));
    }
    tracing::info!(height = storage.get_last_height()?, "data snapshot: database opened, continuing sync from its tip");
    Ok(())
}

fn bar(quiet: bool, template: &str) -> Result<ProgressBar> {
    let pb = if quiet { ProgressBar::hidden() } else { ProgressBar::new(0) };
    pb.set_style(ProgressStyle::with_template(template).map_err(|e| err("progress template", e))?.progress_chars("=> "));
    Ok(pb)
}

async fn download(url: &str, dir: &Path, quiet: bool) -> Result<PathBuf> {
    let name = url.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("data.tgz");
    let (target, part) = (dir.join(name), dir.join(format!("{name}.part")));
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .user_agent(concat!("sth-core/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let remote_len = client.head(url).send().await.ok().filter(|r| r.status().is_success()).and_then(|r| r.content_length());
    let expected_sha = expected_sha256(&client, url).await;

    if target.exists() {
        let len = target.metadata().map(|m| m.len()).unwrap_or(0);
        if remote_len.is_none_or(|r| r == len) && verify_sha(&target, expected_sha.as_deref())? {
            tracing::info!(file = %target.display(), "data snapshot already downloaded");
            return Ok(target);
        }
        let _ = std::fs::remove_file(&target);
    }

    let mut have = part.metadata().map(|m| m.len()).unwrap_or(0);
    if remote_len.is_some_and(|r| have > r) {
        have = 0;
    }
    let mut req = client.get(url);
    if have > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
    }
    let resp = req.send().await?.error_for_status()?;
    let resumed = have > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    if !resumed {
        have = 0;
    }
    let total = resp.content_length().map(|l| l + have).or(remote_len).unwrap_or(0);
    tracing::info!(url, size_mb = total / 1_048_576, resumed_from_mb = have / 1_048_576, "downloading data snapshot");
    let mut file = OpenOptions::new().create(true).write(true).append(resumed).truncate(!resumed).open(&part).map_err(|e| err("create .part", e))?;
    let pb = bar(quiet, "Downloading: [{bar:40}] {bytes} / {total_bytes} ({bytes_per_sec}, ETA: {eta})")?;
    pb.set_length(total);
    pb.set_position(have);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| err("download interrupted (start again to resume)", e))?;
        file.write_all(&chunk).map_err(|e| err("write .part", e))?;
        pb.inc(chunk.len() as u64);
    }
    file.sync_all().map_err(|e| err("fsync .part", e))?;
    drop(file);
    pb.finish_and_clear();
    let got = part.metadata().map(|m| m.len()).unwrap_or(0);
    if total > 0 && got != total {
        return Err(Error::Sync(format!("data snapshot: download incomplete ({got} of {total} bytes) — start again to resume")));
    }
    if !verify_sha(&part, expected_sha.as_deref())? {
        let _ = std::fs::remove_file(&part);
        return Err(Error::Sync("data snapshot: sha256 mismatch — the download was removed, start again".into()));
    }
    std::fs::rename(&part, &target).map_err(|e| err("rename .part", e))?;
    Ok(target)
}

/// `<url>.sha256` (first hex word) when the server publishes one.
async fn expected_sha256(client: &reqwest::Client, url: &str) -> Option<String> {
    let r = client.get(format!("{url}.sha256")).send().await.ok().filter(|r| r.status().is_success())?;
    let text = r.text().await.ok()?;
    let word = text.split_whitespace().next()?.to_ascii_lowercase();
    (word.len() == 64 && word.chars().all(|c| c.is_ascii_hexdigit())).then_some(word)
}

fn verify_sha(path: &Path, expected: Option<&str>) -> Result<bool> {
    let Some(expected) = expected else { return Ok(true) };
    let mut r = BufReader::with_capacity(1 << 20, File::open(path).map_err(|e| err("open archive", e))?);
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = r.read(&mut buf).map_err(|e| err("read archive", e))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let ok = hex::encode(h.finalize()) == expected;
    tracing::info!(ok, "data snapshot: sha256 checked");
    Ok(ok)
}

/// Counts compressed bytes read (unpack progress).
struct Counted<R> {
    inner: R,
    pb: ProgressBar,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pb.inc(n as u64);
        Ok(n)
    }
}

/// Unpack into `<parent>/.data-snapshot-tmp`, find the folder holding `conf` + `db` (`data/` or the archive root),
/// then rename it to `db_path`.
fn install(archive: &Path, db_path: &Path, quiet: bool) -> Result<()> {
    let parent = db_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let staging = parent.join(".data-snapshot-tmp");
    if staging.exists() {
        std::fs::remove_dir_all(&staging).map_err(|e| err("clean staging folder", e))?;
    }
    std::fs::create_dir_all(&staging).map_err(|e| err("create staging folder", e))?;
    let result = (|| {
        let file = File::open(archive).map_err(|e| err("open archive", e))?;
        let pb = bar(quiet, "Unpacking:   [{bar:40}] {bytes} / {total_bytes} ({bytes_per_sec}, ETA: {eta})")?;
        pb.set_length(file.metadata().map(|m| m.len()).unwrap_or(0));
        let reader = Counted { inner: BufReader::with_capacity(1 << 20, file), pb: pb.clone() };
        // `unpack` refuses entries escaping the staging folder (`..`, absolute paths)
        tar::Archive::new(flate2::read::GzDecoder::new(reader)).unpack(&staging).map_err(|e| err("unpack (archive damaged?)", e))?;
        pb.finish_and_clear();
        let root = [staging.join("data"), staging.clone()]
            .into_iter()
            .find(|d| d.join("conf").is_file() && d.join("db").is_file())
            .ok_or_else(|| Error::Sync("data snapshot: the archive holds no sled database (expected data/conf and data/db)".into()))?;
        // the empty database was just closed; sled may release its files a moment later (Windows)
        let mut tries = 0;
        while db_path.exists() {
            match std::fs::remove_dir_all(db_path) {
                Ok(()) => break,
                Err(e) if tries >= 20 => return Err(err("remove the empty database", e)),
                Err(_) => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
        std::fs::rename(&root, db_path).map_err(|e| err("move the unpacked data into place", e))?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// What `snapshot publish` wrote.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Published {
    pub archive: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    pub height: u64,
    pub block_id: String,
    pub core_version: &'static str,
}

/// Hashes and counts everything written through it.
struct Hashing<W> {
    inner: W,
    hash: Sha256,
    bytes: u64,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn files_under(dir: &Path, out: &mut Vec<(PathBuf, u64)>) -> Result<()> {
    for e in std::fs::read_dir(dir).map_err(|e| err("read data folder", e))? {
        let e = e.map_err(|e| err("read data folder", e))?;
        let (p, t) = (e.path(), e.file_type().map_err(|e| err("read data folder", e))?);
        if t.is_dir() {
            files_under(&p, out)?;
        } else if t.is_file() {
            let name = e.file_name().to_string_lossy().into_owned();
            // leftovers of an interrupted write / install are never published
            if !name.ends_with(".tmp") && !name.ends_with(".part") {
                out.push((p, e.metadata().map(|m| m.len()).unwrap_or(0)));
            }
        }
    }
    Ok(())
}

/// Pack the stopped node's database as `<out>/data.tgz` (folder `data/`, the layout `bootstrap` installs) plus
/// `data.tgz.sha256` and `data.tgz.json`. `storage` stays open the whole time: its exclusive lock keeps the node from
/// starting (and writing) while the files are read. A cold store outside `db_path` is packed as `data/cold`.
pub fn publish(storage: &Storage, db_path: &Path, out_dir: &Path, quiet: bool) -> Result<Published> {
    storage.require_full_history("snapshot publish")?;
    let height = storage.get_last_height()?;
    if height == 0 {
        return Err(Error::Sync("snapshot publish: empty database, nothing to publish".into()));
    }
    let block_id = storage.get_block_by_height(height)?.and_then(|b| b.id).unwrap_or_default();
    storage.flush()?;

    let db_abs = std::fs::canonicalize(db_path).map_err(|e| err("data folder", e))?;
    let mut files = Vec::new();
    files_under(&db_abs, &mut files)?;
    let mut roots = vec![(db_abs.clone(), PathBuf::from("data"))];
    if let Some(cold) = Some(storage.cold_status()?).filter(|c| c.enabled && !c.path.is_empty()).and_then(|c| std::fs::canonicalize(&c.path).ok()) {
        if !cold.starts_with(&db_abs) {
            files_under(&cold, &mut files)?;
            roots.push((cold, PathBuf::from("data/cold")));
        }
    }
    let out_abs = std::fs::create_dir_all(out_dir).and_then(|_| std::fs::canonicalize(out_dir)).map_err(|e| err("output folder", e))?;
    if roots.iter().any(|(r, _)| out_abs.starts_with(r)) {
        return Err(Error::Sync("snapshot publish: --out must be outside the data folder".into()));
    }

    let (target, part) = (out_abs.join("data.tgz"), out_abs.join("data.tgz.part"));
    let pb = bar(quiet, "Packing:     [{bar:40}] {bytes} / {total_bytes} ({bytes_per_sec}, ETA: {eta})")?;
    pb.set_length(files.iter().map(|f| f.1).sum());
    let file = File::create(&part).map_err(|e| err("create archive", e))?;
    let sink = Hashing { inner: std::io::BufWriter::with_capacity(1 << 20, file), hash: Sha256::new(), bytes: 0 };
    // the cold store is zstd already: fast gzip keeps packing quick at almost the same size
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(sink, flate2::Compression::fast()));
    tar.follow_symlinks(false);
    for (path, len) in &files {
        let (root, prefix) = roots.iter().filter(|(r, _)| path.starts_with(r)).max_by_key(|(r, _)| r.as_os_str().len()).expect("file under a root");
        let name = prefix.join(path.strip_prefix(root).expect("under root"));
        tar.append_path_with_name(path, &name).map_err(|e| err(&format!("pack {}", path.display()), e))?;
        pb.inc(*len);
    }
    let sink = tar.into_inner().map_err(|e| err("finish tar", e))?.finish().map_err(|e| err("finish gzip", e))?;
    let (mut w, hash, bytes) = (sink.inner, sink.hash, sink.bytes);
    w.flush().map_err(|e| err("flush archive", e))?;
    w.into_inner().map_err(|e| err("flush archive", e.error()))?.sync_all().map_err(|e| err("fsync archive", e))?;
    pb.finish_and_clear();
    std::fs::rename(&part, &target).map_err(|e| err("rename archive", e))?;

    let sha256 = hex::encode(hash.finalize());
    let p = Published { archive: target, sha256: sha256.clone(), bytes, height, block_id, core_version: env!("CARGO_PKG_VERSION") };
    std::fs::write(out_abs.join("data.tgz.sha256"), format!("{sha256}  data.tgz\n")).map_err(|e| err("write .sha256", e))?;
    std::fs::write(out_abs.join("data.tgz.json"), serde_json::to_vec_pretty(&p)?).map_err(|e| err("write .json", e))?;
    tracing::info!(height, size_mb = bytes / 1_048_576, sha256 = %sha256, "data snapshot published");
    Ok(p)
}
