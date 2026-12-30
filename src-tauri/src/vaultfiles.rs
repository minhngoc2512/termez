//! File đính kèm của entry trong kho mật khẩu (private key, chứng chỉ, .env…).
//!
//! - Nội dung: mỗi phiên bản là một "blob" mã hoá XChaCha20-Poly1305 bằng khoá ngẫu nhiên
//!   RIÊNG, lưu ở `<data>/files/<blob>.enc`. Blob không bao giờ bị sửa (thay file = blob mới),
//!   nên đúng những byte đó cũng là thứ được đẩy lên GitHub.
//! - Khoá của blob: trên máy được bọc bằng khoá thiết bị (keychain) rồi để trong SQLite; khi
//!   đồng bộ thì đi trong vault (đã mã hoá bằng master password). Không dùng chung một khoá
//!   cho nhiều máy, vì hai máy cùng tạo khoá sẽ đè nhau lúc merge và làm hỏng file.
//! - Blob không còn ai dùng do đồng bộ được chuyển vào `files/trash/` 30 ngày.

use crate::db;
#[cfg(not(test))]
use crate::keychain;
use base64::Engine;
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use sqlx::SqlitePool;
use std::path::{Component, Path, PathBuf};

pub const MAX_FILE: u64 = 1024 * 1024;
pub const MAX_FILES: usize = 100;
pub const MAX_TOTAL: u64 = 10 * 1024 * 1024;

const MAGIC: &[u8; 4] = b"TZF1";
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const TRASH_DAYS: u64 = 30;

// ---------- Mã hoá ----------

fn random_key() -> [u8; 32] {
    let mut k = [0u8; 32];
    OsRng.fill_bytes(&mut k);
    k
}

/// nonce(24) | ciphertext. `aad` gắn bản mã với id của blob: tráo file này sang file kia sẽ bị phát hiện.
fn seal(key: &[u8], aad: &str, plain: &[u8]) -> anyhow::Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| anyhow::anyhow!("invalid file key"))?;
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(&XNonce::from(nonce), Payload { msg: plain, aad: aad.as_bytes() })
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
    Ok([&nonce[..], &ct].concat())
}

fn unseal(key: &[u8], aad: &str, data: &[u8]) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(data.len() > 24, "encrypted file is damaged");
    let cipher = XChaCha20Poly1305::new_from_slice(key).map_err(|_| anyhow::anyhow!("invalid file key"))?;
    let nonce = XNonce::try_from(&data[..24]).map_err(|_| anyhow::anyhow!("encrypted file is damaged"))?;
    cipher
        .decrypt(&nonce, Payload { msg: &data[24..], aad: aad.as_bytes() })
        .map_err(|_| anyhow::anyhow!("cannot decrypt this file (wrong key or damaged data)"))
}

/// Khoá thiết bị trong keychain. Đọc lỗi → lỗi (không tạo khoá mới đè lên khoá cũ).
#[cfg(not(test))]
fn device_key(create: bool) -> anyhow::Result<Option<Vec<u8>>> {
    const ACCOUNT: &str = "vaultfiles-key";
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(k) = keychain::get_secret(ACCOUNT)? {
        return Ok(Some(B64.decode(k)?));
    }
    if !create {
        return Ok(None);
    }
    let k = random_key();
    keychain::set_secret(ACCOUNT, &B64.encode(k))?;
    Ok(Some(k.to_vec()))
}
/// Test không đụng keychain thật.
#[cfg(test)]
fn device_key(_create: bool) -> anyhow::Result<Option<Vec<u8>>> {
    Ok(Some(vec![7u8; 32]))
}
const NO_KEY: &str = "the key that protects attached files is missing from the system keychain";

/// Khoá blob (base64, như trong vault) → dạng bọc để lưu trong SQLite.
pub fn wrap_key(key_b64: &str, blob: &str) -> anyhow::Result<String> {
    Ok(B64.encode(seal(&device_key(true)?.ok_or_else(|| anyhow::anyhow!(NO_KEY))?, blob, &B64.decode(key_b64)?)?))
}
pub fn unwrap_key(wrapped: &str, blob: &str) -> anyhow::Result<String> {
    Ok(B64.encode(unseal(&device_key(false)?.ok_or_else(|| anyhow::anyhow!(NO_KEY))?, blob, &B64.decode(wrapped)?)?))
}

/// Bản ghi để đưa vào vault. None = khoá thiết bị đã mất / đổi (vd keychain bị xoá) nên không
/// đọc được khoá file: coi như "máy này không đổi gì" để lần kéo về sửa lại, thay vì chặn
/// đồng bộ hay báo nhầm là đã xoá. Keychain lỗi tạm thời (đang khoá) thì vẫn là lỗi.
pub async fn to_sync(pool: &SqlitePool) -> anyhow::Result<Option<Vec<db::VaultFile>>> {
    let rows = db::list_synced_vault_files(pool).await?;
    if rows.is_empty() {
        return Ok(Some(vec![]));
    }
    let Some(dk) = device_key(false)? else { return Ok(None) };
    let mut out = Vec::with_capacity(rows.len());
    for f in rows {
        let Some(key) = B64.decode(&f.key).ok().and_then(|k| unseal(&dk, &f.blob, &k).ok()) else { return Ok(None) };
        out.push(db::VaultFile {
            id: f.id,
            entry_id: f.entry_id,
            path: f.path,
            size: f.size,
            blob: f.blob,
            key: B64.encode(key),
            created_at: f.created_at,
            updated_at: f.updated_at,
        });
    }
    Ok(Some(out))
}

// ---------- Kho blob trên máy ----------

/// Id blob đi vào đường dẫn file và URL → chỉ nhận đúng dạng UUID.
pub fn valid_blob(blob: &str) -> bool {
    uuid::Uuid::parse_str(blob).is_ok_and(|u| u.to_string() == blob)
}

/// `<data>/files`, cạnh file mốc đồng bộ.
pub fn dir(sync_base: &Path) -> PathBuf {
    sync_base.with_file_name("files")
}
fn blob_path(dir: &Path, blob: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(valid_blob(blob), "invalid file id");
    Ok(dir.join(format!("{blob}.enc")))
}
fn trash_path(dir: &Path, blob: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(valid_blob(blob), "invalid file id");
    Ok(dir.join("trash").join(format!("{blob}.enc")))
}

/// Ghi file chỉ chủ tài khoản đọc được, qua file tạm để không để lại file dở.
pub fn write_private(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(|| anyhow::anyhow!("invalid path"))?;
    let tmp = parent.join(format!(".termez-{}.tmp", uuid::Uuid::new_v4()));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let res = (|| {
        let mut f = o.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(res?)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(path)
}

/// Bản mã của blob nếu có trên máy (kể cả đang ở thùng rác).
pub fn read_blob(dir: &Path, blob: &str) -> anyhow::Result<Option<Vec<u8>>> {
    for p in [blob_path(dir, blob)?, trash_path(dir, blob)?] {
        match std::fs::read(&p) {
            Ok(d) => return Ok(Some(d)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}
pub fn has_blob(dir: &Path, blob: &str) -> bool {
    [blob_path(dir, blob), trash_path(dir, blob)].into_iter().flatten().any(|p| p.exists())
}
pub fn write_blob(dir: &Path, blob: &str, data: &[u8]) -> anyhow::Result<()> {
    let p = blob_path(dir, blob)?;
    create_private_dir(dir)?;
    write_private(&p, data)
}

pub fn decrypt_blob(data: &[u8], blob: &str, key_b64: &str) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(data.len() > 4 && &data[..4] == MAGIC, "encrypted file is damaged");
    unseal(&B64.decode(key_b64)?, blob, &data[4..])
}

/// Mã hoá và lưu nội dung mới → (blob, khoá đã bọc).
fn store(dir: &Path, plain: &[u8]) -> anyhow::Result<(String, String)> {
    let blob = uuid::Uuid::new_v4().to_string();
    let key = random_key();
    let wrapped = wrap_key(&B64.encode(key), &blob)?;
    let data = [&MAGIC[..], &seal(&key, &blob, plain)?].concat();
    write_blob(dir, &blob, &data)?;
    Ok((blob, wrapped))
}

/// Người dùng tự xoá/thay file → xoá hẳn blob nếu không bản ghi nào còn dùng.
async fn drop_blobs(pool: &SqlitePool, dir: &Path, blobs: &[String]) -> anyhow::Result<()> {
    let used = db::vault_file_blobs(pool).await?;
    for b in blobs.iter().filter(|b| !used.contains(*b)) {
        let _ = std::fs::remove_file(blob_path(dir, b)?);
    }
    Ok(())
}

/// Đồng bộ làm một số blob không còn ai dùng → chuyển vào thùng rác (30 ngày); đồng thời lấy
/// lại blob đang cần từ thùng rác (vd khôi phục phiên bản cũ).
pub async fn tidy(pool: &SqlitePool, dir: &Path) -> anyhow::Result<()> {
    let used = db::vault_file_blobs(pool).await?;
    let trash = dir.join("trash");
    for b in &used {
        let (Ok(p), Ok(t)) = (blob_path(dir, b), trash_path(dir, b)) else { continue };
        if !p.exists() && t.exists() {
            let _ = std::fs::rename(&t, &p);
        }
    }
    let name = |p: &Path| p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|f| f.path()) {
        let b = name(&f);
        if !valid_blob(&b) || used.contains(&b) {
            continue;
        }
        create_private_dir(&trash)?;
        let t = trash_path(dir, &b)?;
        if std::fs::rename(&f, &t).is_ok() {
            // Tính 30 ngày từ lúc vào thùng rác, không phải lúc tạo file.
            if let Ok(h) = std::fs::File::options().append(true).open(&t) {
                let _ = h.set_modified(std::time::SystemTime::now());
            }
        }
    }
    for f in std::fs::read_dir(&trash).into_iter().flatten().flatten() {
        let old = f
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() > TRASH_DAYS * 86400);
        if old && valid_blob(&name(&f.path())) {
            let _ = std::fs::remove_file(f.path());
        }
    }
    Ok(())
}

// ---------- Đọc file / thư mục người dùng chọn ----------

#[derive(Debug)]
struct Picked {
    /// Đường dẫn tương đối, luôn dùng "/" (gồm cả tên thư mục được chọn).
    rel: String,
    src: PathBuf,
    size: u64,
}

fn rel_name(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn human(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / 1048576.0)
    } else {
        format!("{} KB", n.div_ceil(1024))
    }
}

/// Liệt kê file cần thêm. Trong thư mục: bỏ qua symlink / file đặc biệt / file quá lớn và báo
/// lại; quá số lượng hoặc tổng dung lượng thì từ chối cả lượt (dừng sớm, không quét hết).
fn collect(paths: &[String]) -> anyhow::Result<(Vec<Picked>, Vec<String>)> {
    let mut out: Vec<Picked> = Vec::new();
    let mut skipped = Vec::new();
    let mut total = 0u64;
    let mut push = |out: &mut Vec<Picked>, rel: String, src: PathBuf, size: u64| -> anyhow::Result<()> {
        total += size;
        anyhow::ensure!(out.len() < MAX_FILES, "Too many files: an entry can hold up to {MAX_FILES} files.");
        anyhow::ensure!(total <= MAX_TOTAL, "Too large: an entry can hold up to {} of files.", human(MAX_TOTAL));
        if out.iter().any(|p| p.rel == rel) {
            anyhow::bail!("Two of the selected files are both named \"{rel}\".");
        }
        out.push(Picked { rel, src, size });
        Ok(())
    };
    for p in paths {
        let root = PathBuf::from(p);
        let meta = std::fs::metadata(&root).map_err(|e| anyhow::anyhow!("Cannot read {p}: {e}"))?;
        if meta.is_file() {
            let rel = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            anyhow::ensure!(
                meta.len() <= MAX_FILE,
                "\"{rel}\" is {} — the limit is {} per file.",
                human(meta.len()),
                human(MAX_FILE)
            );
            push(&mut out, rel, root, meta.len())?;
            continue;
        }
        anyhow::ensure!(meta.is_dir(), "\"{p}\" is not a regular file or folder.");
        let base = root.parent().map(Path::to_path_buf).unwrap_or_default();
        for (seen, item) in walkdir::WalkDir::new(&root).sort_by_file_name().into_iter().enumerate() {
            anyhow::ensure!(seen < 5000, "\"{p}\" contains too many items.");
            let item = item.map_err(|e| anyhow::anyhow!("Cannot read folder: {e}"))?;
            if item.file_type().is_dir() {
                continue;
            }
            let rel = rel_name(item.path().strip_prefix(&base).unwrap_or(item.path()));
            if !item.file_type().is_file() {
                skipped.push(format!("{rel} (link or special file)"));
                continue;
            }
            let size = item.metadata().map_err(|e| anyhow::anyhow!("Cannot read {rel}: {e}"))?.len();
            if size > MAX_FILE {
                skipped.push(format!("{rel} ({}, over the {} limit)", human(size), human(MAX_FILE)));
                continue;
            }
            push(&mut out, rel, item.path().to_path_buf(), size)?;
        }
    }
    Ok((out, skipped))
}

/// Đọc tối đa MAX_FILE byte (file có thể vừa lớn thêm sau khi kiểm tra kích thước).
fn read_limited(path: &Path) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_FILE + 1).read_to_end(&mut data))
        .map_err(|e| anyhow::anyhow!("Cannot read {}: {e}", path.display()))?;
    anyhow::ensure!(data.len() as u64 <= MAX_FILE, "{} is over the {} limit.", path.display(), human(MAX_FILE));
    Ok(data)
}

#[derive(Debug, Default, serde::Serialize)]
pub struct AddResult {
    pub added: usize,
    /// File bị bỏ qua, kèm lý do.
    pub skipped: Vec<String>,
    /// Trùng tên với file đã có: chưa thêm gì, giao diện hỏi rồi gọi lại với `replace`.
    pub conflicts: Vec<String>,
}

pub async fn add(
    pool: &SqlitePool,
    dir: &Path,
    entry_id: &str,
    paths: &[String],
    local_only: bool,
    replace: bool,
) -> anyhow::Result<AddResult> {
    db::get_entry(pool, entry_id).await.map_err(|_| anyhow::anyhow!("This entry no longer exists."))?;
    let (picked, skipped) = collect(paths)?;
    if picked.is_empty() {
        anyhow::ensure!(!skipped.is_empty(), "There are no files to add.");
        return Ok(AddResult { skipped, ..Default::default() });
    }
    let have = db::list_vault_files(pool, entry_id).await?;
    let clash = |rel: &str| have.iter().find(|f| f.path == rel);
    let conflicts: Vec<String> = picked.iter().filter(|p| clash(&p.rel).is_some()).map(|p| p.rel.clone()).collect();
    if !conflicts.is_empty() && !replace {
        return Ok(AddResult { added: 0, skipped, conflicts });
    }
    let kept: Vec<_> = have.iter().filter(|f| !conflicts.contains(&f.path)).collect();
    let total = kept.iter().map(|f| f.size as u64).chain(picked.iter().map(|p| p.size)).sum::<u64>();
    anyhow::ensure!(kept.len() + picked.len() <= MAX_FILES, "Too many files: an entry can hold up to {MAX_FILES} files.");
    anyhow::ensure!(total <= MAX_TOTAL, "Too large: an entry can hold up to {} of files.", human(MAX_TOTAL));

    // Đọc hết trước khi ghi gì: một file không đọc được thì cả lượt không đổi.
    let mut contents = Vec::with_capacity(picked.len());
    for p in &picked {
        contents.push(read_limited(&p.src)?);
    }
    let mut old = Vec::new();
    for (p, data) in picked.iter().zip(&contents) {
        let (blob, key) = store(dir, data)?;
        match clash(&p.rel) {
            Some(f) => {
                // Chọn "chỉ trên máy này" thì nội dung mới không được đi theo bản ghi đang đồng bộ.
                // Ngược lại, file đang chỉ-trên-máy vẫn giữ nguyên như vậy.
                let id = if local_only { db::set_vault_file_local(pool, &f.id, true).await? } else { f.id.clone() };
                db::set_vault_file_content(pool, &id, data.len() as i64, &blob, &key).await?;
                old.push(f.blob.clone());
            }
            None => db::insert_vault_file(pool, entry_id, &p.rel, data.len() as i64, &blob, &key, local_only).await?,
        }
    }
    drop_blobs(pool, dir, &old).await?;
    Ok(AddResult { added: picked.len(), skipped, conflicts: vec![] })
}

/// Thay nội dung một file, giữ nguyên tên và vị trí.
pub async fn replace(pool: &SqlitePool, dir: &Path, id: &str, src: &str) -> anyhow::Result<()> {
    let f = db::get_vault_file(pool, id).await?;
    let meta = std::fs::metadata(src).map_err(|e| anyhow::anyhow!("Cannot read {src}: {e}"))?;
    anyhow::ensure!(meta.is_file(), "\"{src}\" is not a regular file.");
    let data = read_limited(Path::new(src))?;
    let others: i64 = db::list_vault_files(pool, &f.entry_id).await?.iter().filter(|o| o.id != id).map(|o| o.size).sum();
    anyhow::ensure!(
        others as u64 + data.len() as u64 <= MAX_TOTAL,
        "Too large: an entry can hold up to {} of files.",
        human(MAX_TOTAL)
    );
    let (blob, key) = store(dir, &data)?;
    db::set_vault_file_content(pool, id, data.len() as i64, &blob, &key).await?;
    drop_blobs(pool, dir, &[f.blob]).await
}

pub async fn delete(pool: &SqlitePool, dir: &Path, id: &str) -> anyhow::Result<()> {
    let f = db::get_vault_file(pool, id).await?;
    db::delete_vault_file(pool, id).await?;
    drop_blobs(pool, dir, &[f.blob]).await
}

/// Xoá mọi file của một entry (khi người dùng xoá entry).
pub async fn delete_of_entry(pool: &SqlitePool, dir: &Path, entry_id: &str) -> anyhow::Result<()> {
    let files = db::list_vault_files(pool, entry_id).await?;
    for f in &files {
        db::delete_vault_file(pool, &f.id).await?;
    }
    drop_blobs(pool, dir, &files.into_iter().map(|f| f.blob).collect::<Vec<_>>()).await
}

// ---------- Lưu ra máy ----------

/// Tên an toàn cho một thành phần đường dẫn (tên có thể đến từ máy chạy hệ điều hành khác).
fn safe_component(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() || matches!(c, '/' | '\\') || (cfg!(windows) && r#":*?"<>|"#.contains(c)) { '_' } else { c })
        .collect();
    match s.trim() {
        "" | "." | ".." => "_".into(),
        t => t.to_string(),
    }
}

/// "a.pem" → "a (2).pem" cho tới khi chưa tồn tại.
fn unique(path: PathBuf) -> PathBuf {
    if std::fs::symlink_metadata(&path).is_err() {
        return path;
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
    (2..)
        .map(|i| path.with_file_name(format!("{stem} ({i}){ext}")))
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .unwrap()
}

/// Lưu mọi file vào thư mục MỚI `<parent>/<title>`, giữ cấu trúc. Trả về thư mục đã tạo.
pub fn export_all(parent: &Path, title: &str, files: &[(String, Vec<u8>)]) -> anyhow::Result<PathBuf> {
    let root = unique(parent.join(safe_component(title)));
    create_private_dir(&root)?;
    for (rel, data) in files {
        let mut p = root.clone();
        for c in rel.split('/').filter(|c| !c.is_empty()) {
            p.push(safe_component(c));
        }
        if let Some(d) = p.parent() {
            create_private_dir(d)?;
        }
        write_private(&unique(p), data)?;
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("termez-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }
    async fn entry(dir: &Path) -> (SqlitePool, String) {
        let pool = db::init_pool(&dir.join("t.db")).await.unwrap();
        let input: db::VaultEntryInput = serde_json::from_value(serde_json::json!({ "title": "AWS" })).unwrap();
        db::upsert_entry(&pool, &input, "e1", false).await.unwrap();
        (pool, "e1".into())
    }
    async fn content(pool: &SqlitePool, dir: &Path, id: &str) -> Vec<u8> {
        let f = db::get_vault_file(pool, id).await.unwrap();
        let key = unwrap_key(&f.key, &f.blob).unwrap();
        decrypt_blob(&read_blob(dir, &f.blob).unwrap().unwrap(), &f.blob, &key).unwrap()
    }

    #[tokio::test]
    async fn folder_roundtrip_keeps_structure_and_is_encrypted() {
        let d = tmp();
        let (pool, e) = entry(&d).await;
        let src = d.join("keys");
        std::fs::create_dir_all(src.join("prod/empty")).unwrap();
        std::fs::write(src.join("id_rsa"), b"-----BEGIN KEY-----").unwrap();
        std::fs::write(src.join("prod/cert.p12"), [0u8, 255, 1, 2]).unwrap();
        std::fs::write(src.join("big.log"), vec![0u8; MAX_FILE as usize + 1]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", src.join("link")).unwrap();

        let files = d.join("files");
        let r = add(&pool, &files, &e, &[s(&src)], false, false).await.unwrap();
        assert_eq!(r.added, 2);
        assert_eq!(r.skipped.len(), if cfg!(unix) { 2 } else { 1 }, "{:?}", r.skipped);
        let list = db::list_vault_files(&pool, &e).await.unwrap();
        assert_eq!(list.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["keys/id_rsa", "keys/prod/cert.p12"]);
        assert_eq!(content(&pool, &files, &list[1].id).await, [0u8, 255, 1, 2]);

        // Trên đĩa và trong SQLite không có bản rõ.
        let raw = read_blob(&files, &list[0].blob).unwrap().unwrap();
        assert!(!raw.windows(5).any(|w| w == b"BEGIN"));

        let mut out = Vec::new();
        for f in &list {
            out.push((f.path.clone(), content(&pool, &files, &f.id).await));
        }
        let root = export_all(&d, "AWS", &out).unwrap();
        assert_eq!(std::fs::read(root.join("keys/id_rsa")).unwrap(), b"-----BEGIN KEY-----");
        assert_ne!(export_all(&d, "AWS", &out).unwrap(), root, "không ghi đè thư mục đã có");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(root.join("keys/id_rsa")), 0o600);
            assert_eq!(mode(files.join(format!("{}.enc", list[0].blob))), 0o600);
        }
    }

    #[tokio::test]
    async fn same_name_asks_then_replaces_and_delete_removes_blob() {
        let d = tmp();
        let (pool, e) = entry(&d).await;
        let files = d.join("files");
        let f = d.join("a.pem");
        std::fs::write(&f, b"old").unwrap();
        add(&pool, &files, &e, &[s(&f)], false, false).await.unwrap();
        let old = db::list_vault_files(&pool, &e).await.unwrap().remove(0);

        std::fs::write(&f, b"new").unwrap();
        let r = add(&pool, &files, &e, &[s(&f)], false, false).await.unwrap();
        assert_eq!((r.added, r.conflicts.len()), (0, 1));
        assert_eq!(content(&pool, &files, &old.id).await, b"old", "chưa đồng ý thì chưa thay");

        add(&pool, &files, &e, &[s(&f)], false, true).await.unwrap();
        let now = db::list_vault_files(&pool, &e).await.unwrap();
        assert_eq!((now.len(), now[0].id == old.id, now[0].blob == old.blob), (1, true, false));
        assert_eq!(content(&pool, &files, &old.id).await, b"new");
        assert!(read_blob(&files, &old.blob).unwrap().is_none(), "bản cũ bị xoá hẳn");

        // Thay bằng bản "chỉ trên máy này" → không còn trong danh sách đồng bộ.
        add(&pool, &files, &e, &[s(&f)], true, true).await.unwrap();
        assert!(db::list_synced_vault_files(&pool).await.unwrap().is_empty());
        add(&pool, &files, &e, &[s(&f)], false, true).await.unwrap();
        assert!(db::list_synced_vault_files(&pool).await.unwrap().is_empty(), "không tự bật đồng bộ lại");
        let now = db::list_vault_files(&pool, &e).await.unwrap();

        delete(&pool, &files, &now[0].id).await.unwrap();
        assert!(read_blob(&files, &now[0].blob).unwrap().is_none());
    }

    #[tokio::test]
    async fn limits_refuse_without_changing_anything() {
        let d = tmp();
        let (pool, e) = entry(&d).await;
        let files = d.join("files");
        let many = d.join("node_modules");
        std::fs::create_dir_all(&many).unwrap();
        for i in 0..MAX_FILES + 1 {
            std::fs::write(many.join(i.to_string()), b"x").unwrap();
        }
        assert!(add(&pool, &files, &e, &[s(&many)], false, false).await.is_err());
        let heavy = d.join("heavy");
        std::fs::create_dir_all(&heavy).unwrap();
        for i in 0..11 {
            std::fs::write(heavy.join(i.to_string()), vec![1u8; MAX_FILE as usize]).unwrap();
        }
        assert!(add(&pool, &files, &e, &[s(&heavy)], false, false).await.is_err());
        let big = d.join("big");
        std::fs::write(&big, vec![0u8; MAX_FILE as usize + 1]).unwrap();
        assert!(add(&pool, &files, &e, &[s(&big)], false, false).await.is_err());
        assert!(db::list_vault_files(&pool, &e).await.unwrap().is_empty());
        assert!(!files.exists());
    }

    #[tokio::test]
    async fn trash_keeps_blobs_dropped_by_sync() {
        let d = tmp();
        let (pool, e) = entry(&d).await;
        let files = d.join("files");
        let f = d.join("k");
        std::fs::write(&f, b"x").unwrap();
        add(&pool, &files, &e, &[s(&f)], false, false).await.unwrap();
        let rec = db::list_vault_files(&pool, &e).await.unwrap().remove(0);
        db::delete_vault_file(&pool, &rec.id).await.unwrap(); // như khi áp vault từ cloud
        tidy(&pool, &files).await.unwrap();
        assert!(!files.join(format!("{}.enc", rec.blob)).exists());
        assert!(read_blob(&files, &rec.blob).unwrap().is_some(), "còn trong thùng rác");
    }

    #[test]
    fn tampering_and_bad_names_are_rejected() {
        let k = random_key();
        let mut ct = seal(&k, "blob-a", b"secret").unwrap();
        assert!(unseal(&k, "blob-b", &ct).is_err(), "tráo blob phải bị phát hiện");
        *ct.last_mut().unwrap() ^= 1;
        assert!(unseal(&k, "blob-a", &ct).is_err());
        assert!(!valid_blob("../../etc/passwd") && !valid_blob(""));

        let d = tmp();
        let root = export_all(&d, "../x", &[("../../evil".into(), b"1".to_vec())]).unwrap();
        assert_eq!(root.parent().unwrap(), d);
        assert!(root.join("_/_/evil").exists());
    }
}
