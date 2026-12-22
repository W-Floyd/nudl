// SPDX-License-Identifier: GPL-3.0-only

//! Hyundai Mobis's open-source packages (the source and licence notices for each
//! head unit platform), published at mobis.com/en/tech/rnd.do.
//!
//! The page hard-codes one tab per vehicle model, each calling `fnOpenSource(model)`,
//! which POSTs the model to `opensourceSelect.do` for its platforms and two zips each
//! (`OSA`: source, `OSB`: licence notice). `FileDown.do` serves them, but sends no
//! Content-Length and ignores Range, so a file is fetched whole or not at all; speed
//! comes from several files at once, spread over the proxies.
//!
//! Zips land in `<root>/mobis/<file id>/<stored name>` with `<stored name>.sha256`
//! once whole (many models share a file, so it is keyed by id), and
//! `<root>/mobis/index.tsv` maps model, platform and brand to them.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use reqwest::header;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, sync::Semaphore, task::JoinSet};
use tokio_stream::StreamExt;
use tracing::warn;

use crate::{client::NuClient, notices::hex};

const PAGE: &str = "https://www.mobis.com/en/tech/rnd.do";
const SELECT: &str = "https://www.mobis.com/index/opensourceSelect.do";
const DOWN: &str = "https://www.mobis.com/cmm/fms/FileDown.do";
const AGENT: &str = "Mozilla/5.0";
/// Requests in flight at once; the site is one origin and not built for more.
const PARALLEL: usize = 4;

#[derive(Debug, Deserialize)]
struct Reply {
    #[serde(rename = "rtnMap")]
    map: Map,
}

#[derive(Debug, Deserialize)]
struct Map {
    flist: Vec<Row>,
}

#[derive(Clone, Debug, Deserialize)]
struct Row {
    #[serde(rename = "osPlatform")]
    platform: String,
    #[serde(rename = "osAtchFileId")]
    source_id: String,
    #[serde(rename = "osAtchFileNm")]
    source_name: String,
    #[serde(rename = "olAtchFileId")]
    notice_id: String,
    #[serde(rename = "olAtchFileNm")]
    notice_name: String,
}

#[derive(Clone, Debug)]
pub struct Package {
    pub model: String,
    pub platform: String,
    pub files: [File; 2],
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct File {
    pub id: String,
    pub name: String,
}

impl File {
    fn path(&self, root: &Path) -> PathBuf {
        root.join("mobis").join(&self.id).join(&self.name)
    }

    fn url(&self) -> String {
        format!(
            "{DOWN}?fileId={}&fileSn=0&fileNm={}",
            urlencoding::encode(&self.id),
            urlencoding::encode(&self.name),
        )
    }
}

fn models(html: &str) -> Vec<String> {
    const CALL: &str = "fnOpenSource('";

    let mut out: Vec<String> = html
        .split(CALL)
        .skip(1)
        .filter_map(|s| s.split_once('\'').map(|(m, _)| m.replace("&amp;", "&")))
        .collect();
    out.sort();
    out.dedup();

    out
}

async fn rows(client: &NuClient, model: &str) -> Result<Vec<Row>> {
    let reply: Reply = client
        .client()
        .post(SELECT)
        .header(header::USER_AGENT, AGENT)
        .header(header::REFERER, PAGE)
        .header("X-Requested-With", "XMLHttpRequest")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded; charset=UTF-8")
        .body(format!("model={}", urlencoding::encode(model).replace("%20", "+")))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    Ok(reply.map.flist)
}

/// Every model's packages.
pub async fn list(client: &Arc<NuClient>) -> Result<Vec<Package>> {
    let html = client
        .client()
        .get(PAGE)
        .header(header::USER_AGENT, AGENT)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let models = models(&html);
    if models.is_empty() {
        bail!("No models found on {PAGE}; the page changed");
    }

    let permits = Arc::new(Semaphore::new(PARALLEL));
    let mut set = JoinSet::new();
    for model in models {
        let (client, permits) = (client.clone(), permits.clone());
        set.spawn(async move {
            let _permit = permits.acquire().await?;
            let rows = rows(&client, &model)
                .await
                .with_context(|| format!("Failed to list {model}"))?;

            anyhow::Ok((model, rows))
        });
    }

    let mut out = vec![];
    while let Some(r) = set.join_next().await {
        let (model, rows) = r??;
        out.extend(rows.into_iter().map(|r| Package {
            model: model.clone(),
            platform: r.platform,
            files: [
                File { id: r.source_id, name: r.source_name },
                File { id: r.notice_id, name: r.notice_name },
            ],
        }));
    }
    out.sort_by(|a, b| (&a.model, &a.platform).cmp(&(&b.model, &b.platform)));

    Ok(out)
}

fn sum_path(zip: &Path) -> PathBuf {
    PathBuf::from(format!("{}.sha256", zip.display()))
}

/// What a file request answers when the file is not there: the site's own 404 page, with a
/// 200 status.
#[derive(Debug)]
pub(crate) struct WebPage;

impl std::fmt::Display for WebPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server sent a web page, not the file (it is gone, or the id is wrong)")
    }
}

impl std::error::Error for WebPage {}

fn is_web_page(head: &[u8]) -> bool {
    let head = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    let head = head.trim_ascii_start().to_ascii_lowercase();

    head.starts_with(b"<!doctype html") || head.starts_with(b"<html")
}

/// Fetch `url` whole into `path` and return the SHA-256, for a server that sends no length
/// and ignores ranges.
pub(crate) async fn fetch(client: &NuClient, url: &str, referer: &str, path: &Path) -> Result<String> {
    let part = PathBuf::from(format!("{}.part", path.display()));
    let r = client
        .client()
        .get(url)
        .header(header::USER_AGENT, AGENT)
        .header(header::REFERER, referer)
        .send()
        .await?
        .error_for_status()?;

    let mut out = tokio::fs::File::create(&part)
        .await
        .with_context(|| format!("Failed to create {part:?}"))?;
    let (mut hasher, mut size, mut head) = (Sha256::new(), 0u64, vec![]);
    let mut stream = r.bytes_stream();
    // With no length to show a bar against, a large file would otherwise be silent until done.
    let mut last = std::time::Instant::now();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
        size += chunk.len() as u64;
        if head.len() < 64 {
            head.extend_from_slice(&chunk[..chunk.len().min(64 - head.len())]);
        }
        if last.elapsed() >= std::time::Duration::from_secs(30) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            eprintln!("{name}: {} MB so far", size / 1_000_000);
            last = std::time::Instant::now();
        }
    }
    out.flush().await?;
    // An unknown file id gets an empty 200 rather than an error.
    if size == 0 {
        let _ = tokio::fs::remove_file(&part).await;
        bail!("Empty response");
    }
    // A missing one, a 200 with the site's 404 page.
    if is_web_page(&head) {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(WebPage.into());
    }
    tokio::fs::rename(&part, path)
        .await
        .with_context(|| format!("Failed to rename {part:?}"))?;

    Ok(hex(&hasher.finalize()))
}

/// Whether the file was fetched; false when the server no longer has it.
async fn fetch_retrying(client: &NuClient, file: &File, path: &Path, retries: u8) -> Result<bool> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("Failed to create {dir:?}"))?;
    }

    let mut attempt = 0;
    loop {
        match fetch(client, &file.url(), PAGE, path).await {
            Ok(sum) => {
                let line = format!("{sum}  {}\n", file.name);
                tokio::fs::write(sum_path(path), line).await?;
                crate::manifest::ensure(path.to_path_buf()).await;

                return Ok(true);
            }
            // Not worth retrying, and not a failure of the run: it is asked for again next time.
            Err(e) if e.is::<WebPage>() => {
                warn!("{}: {e:#}; skipped", file.name);

                return Ok(false);
            }
            Err(e) if attempt < retries => {
                attempt += 1;
                warn!("{}: {e:#}; retry {attempt}/{retries}", file.name);
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Model families by brand. Mobis lists models alone (`EV6 ME (CV1)`), never whose they are.
/// A model Mobis adds that none of these starts gets no brand until it is added here.
const FAMILIES: &[(&str, &str)] = &[
    ("AEROCITY", "hyundai"), ("ALCAZAR", "hyundai"), ("AVANTE", "hyundai"), ("AZERA", "hyundai"), ("BAYON", "hyundai"),
    ("CASPER", "hyundai"), ("COUNTY", "hyundai"), ("CRETA", "hyundai"), ("ELANTRA", "hyundai"),
    ("ELECTRIC BUS", "hyundai"), ("EXTER", "hyundai"), ("GRAND I10", "hyundai"), ("GRANDEUR", "hyundai"),
    ("HB20", "hyundai"), ("HEAVY-DUTY TRK", "hyundai"), ("I10", "hyundai"), ("I20", "hyundai"),
    ("I30", "hyundai"), ("INSTER", "hyundai"), ("IONIQ", "hyundai"), ("KONA", "hyundai"),
    ("MIGHTY", "hyundai"), ("NEXO", "hyundai"), ("PALISADE", "hyundai"), ("PAVISE", "hyundai"),
    ("PORTER", "hyundai"), ("SANTAFE", "hyundai"), ("SOLARIS", "hyundai"), ("SOLATI", "hyundai"),
    ("SONATA", "hyundai"), ("STARGAZER", "hyundai"), ("STARIA", "hyundai"), ("TUCSON", "hyundai"),
    ("UNIVERSE", "hyundai"), ("VELOSTER", "hyundai"), ("VENUE", "hyundai"), ("VERNA", "hyundai"),
    ("XCIENT", "hyundai"),
    ("BONGO", "kia"), ("CADENZA", "kia"), ("CARENS", "kia"), ("CARNIVAL", "kia"),
    ("GRAND CARNIVAL", "kia"), ("CEED", "kia"), ("EV2", "kia"), ("EV3", "kia"), ("EV4", "kia"),
    ("EV5", "kia"), ("EV6", "kia"), ("EV9", "kia"), ("FORTE", "kia"), ("GRANBIRD", "kia"),
    ("K3", "kia"), ("K4", "kia"), ("K5", "kia"), ("K7", "kia"), ("K8", "kia"), ("K9", "kia"),
    ("MOHAVE", "kia"), ("MORNING", "kia"), ("NIRO", "kia"), ("PV5", "kia"), ("RAY", "kia"),
    ("RIO", "kia"), ("SELTOS", "kia"), ("SONET", "kia"), ("SORENTO", "kia"), ("SOUL", "kia"),
    ("SPORTAGE", "kia"), ("STINGER", "kia"), ("STONIC", "kia"), ("SYROS", "kia"), ("TASMAN", "kia"),
    ("TELLURIDE", "kia"),
    ("G70", "genesis"), ("G80", "genesis"), ("G90", "genesis"), ("GV60", "genesis"),
    ("GV70", "genesis"), ("GV80", "genesis"), ("GV90", "genesis"),
];

/// The brand of a Mobis model, by the longest family its name starts with as a word
/// (`BONGO-3 EV`, `GRAND I10`); "" if none does.
fn brand(model: &str) -> &'static str {
    let model = model.to_ascii_uppercase();

    FAMILIES
        .iter()
        .filter(|(f, _)| {
            model
                .strip_prefix(f)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '-']))
        })
        .max_by_key(|(f, _)| f.len())
        .map_or("", |(_, b)| b)
}

fn index_tsv(packages: &[Package]) -> String {
    let mut s = String::from("model\tplatform\tfile id\tname\tbrand\n");
    for p in packages {
        for f in &p.files {
            let _ = writeln!(s, "{}\t{}\t{}\t{}\t{}", p.model, p.platform, f.id, f.name, brand(&p.model));
        }
    }

    s
}

/// Bring every package's zips into `<root>/mobis`. With `plan_only`, report how many
/// are missing and stop. Returns the number fetched (or that would be).
pub async fn sync(
    client: &Arc<NuClient>,
    root: &Path,
    plan_only: bool,
    workers: usize,
    retries: u8,
) -> Result<usize> {
    let packages = list(client).await?;
    let distinct: BTreeMap<&File, ()> = packages.iter().flat_map(|p| &p.files).map(|f| (f, ())).collect();
    let todo: Vec<File> = distinct
        .into_keys()
        .filter(|f| !(sum_path(&f.path(root)).exists() && f.path(root).exists()))
        .cloned()
        .collect();
    let mut unknown: Vec<&str> = packages.iter().map(|p| p.model.as_str()).filter(|m| brand(m).is_empty()).collect();
    unknown.dedup();
    if !unknown.is_empty() {
        warn!("mobis: no brand known for {}; add them to mobis::FAMILIES", unknown.join(", "));
    }
    eprintln!(
        "mobis: {} models' packages, {} distinct files, {} to download",
        packages.len(),
        packages.iter().flat_map(|p| &p.files).collect::<std::collections::BTreeSet<_>>().len(),
        todo.len(),
    );
    if plan_only {
        return Ok(todo.len());
    }

    let permits = Arc::new(Semaphore::new(workers.max(1)));
    let mut set = JoinSet::new();
    for file in &todo {
        let (client, permits, file, path) = (client.clone(), permits.clone(), file.clone(), file.path(root));
        set.spawn(async move {
            let _permit = permits.acquire().await?;
            let r = fetch_retrying(&client, &file, &path, retries).await;

            anyhow::Ok((file, r))
        });
    }
    let (mut failed, mut fetched) = (vec![], 0);
    while let Some(r) = set.join_next().await {
        match r?? {
            (_, Ok(true)) => fetched += 1,
            (_, Ok(false)) => {}
            (file, Err(e)) => failed.push(format!("{}: {e:#}", file.name)),
        }
    }

    // Zips from before manifests, or whose manifest could not be written then.
    for file in packages.iter().flat_map(|p| &p.files).collect::<std::collections::BTreeSet<_>>() {
        let path = file.path(root);
        if sum_path(&path).exists() && path.exists() {
            crate::manifest::ensure(path).await;
        }
    }

    let dir = root.join("mobis");
    tokio::fs::create_dir_all(&dir).await?;
    tokio::fs::write(dir.join("index.tsv"), index_tsv(&packages)).await?;

    if !failed.is_empty() {
        for f in &failed {
            eprintln!("  {f}");
        }
        bail!("{} Mobis downloads failed; rerun to retry", failed.len());
    }
    eprintln!("mobis: {fetched} downloaded, {} skipped", todo.len() - fetched);

    Ok(fetched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_web_page_from_a_file() {
        assert!(is_web_page(b"<!DOCTYPE html>\n<html lang=\"ko\">"));
        assert!(is_web_page(b"\xef\xbb\xbf  \n<HTML>"));
        assert!(!is_web_page(b"PK\x03\x04"));
        assert!(!is_web_page(b"7z\xbc\xaf\x27\x1c"));
        assert!(!is_web_page(b"\x89PNG\r\n\x1a\n"));
        assert!(!is_web_page(b""));
    }

    #[test]
    fn brands() {
        for (model, want) in [
            ("EV6 ME (CV1)", "kia"),
            ("IONIQ 5 USA ROBO-TAXI (NE1aW)", "hyundai"),
            ("GRAND I10 (AI3)", "hyundai"),
            ("I10 (AC3)", "hyundai"),
            ("GRAND CARNIVAL INDIA (YPi)", "kia"),
            ("BONGO-3 EV (PUEV)", "kia"),
            ("PORTER-II (HR)", "hyundai"),
            ("HEAVY-DUTY TRK FCEV (QZFC)", "hyundai"),
            ("G70 SHOOTING BRAKE BR (IK SB)", "genesis"),
            ("K3 MEXICO (BL7m)", "kia"),
            ("AEROCITY L/DECK (CYEV L/DECK)", "hyundai"),
            ("K30 (XX)", ""),
            ("TY (TY)", ""),
        ] {
            assert_eq!(brand(model), want, "{model}");
        }
    }

    #[test]
    fn finds_models() {
        let html = r#"function fnOpenSource(model) {}
            <a onclick="fnOpenSource('EV6 ME (CV1)');">x</a>
            <a onclick="fnOpenSource('EV6 ME (CV1)');">x</a>
            <a onclick="fnOpenSource('A &amp; B');">y</a>"#;

        assert_eq!(models(html), ["A & B", "EV6 ME (CV1)"]);
    }
}
