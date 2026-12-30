//! Cloud sync qua GitHub: gom toàn bộ dữ liệu + secret → mã hóa E2E (Argon2id +
//! XChaCha20-Poly1305) bằng master password → đẩy `vault.enc` lên repo GitHub private.
//! GitHub chỉ thấy ciphertext; cần master password mới giải mã được (zero-knowledge).

use crate::db::{DbConnection, DbGroup, Group, Host, SshKey, StorageBucket, Tunnel, VaultEntry, VaultFile};
use argon2::Argon2;
use chacha20poly1305::aead::Aead;
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const VAULT_PATH: &str = "vault.enc";
const MAGIC: &[u8; 4] = b"TZV1";

/// Toàn bộ dữ liệu đồng bộ (secret gom từ keychain vào `secrets`).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Vault {
    pub version: u32,
    pub hosts: Vec<Host>,
    pub groups: Vec<Group>,
    pub keys: Vec<SshKey>,
    pub tunnels: Vec<Tunnel>,
    #[serde(default)]
    pub entries: Vec<VaultEntry>,
    #[serde(default)]
    pub folders: Vec<String>,
    #[serde(default)]
    pub buckets: Vec<StorageBucket>,
    /// account keychain -> giá trị (mật khẩu host, private key, passphrase, proxy pass…)
    pub secrets: HashMap<String, String>,
    /// Kết nối database (từ v0.4.0). Để `Option` và tách riêng mật khẩu khỏi `secrets`
    /// vì bản cũ không biết các trường này: chúng bỏ qua khi đọc và làm rơi khi ghi.
    /// Vault thiếu trường (None) = do bản cũ ghi → coi như phía đó KHÔNG đổi gì về
    /// database, không phải đã xoá hết.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_connections: Option<Vec<DbConnection>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_groups: Option<Vec<DbGroup>>,
    /// Mật khẩu / key JSON của kết nối database (`dbpass:<id>` → giá trị).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_secrets: Option<HashMap<String, String>>,
    /// File đính kèm của entry (từ v0.4.4): chỉ thông tin + khoá; nội dung mã hoá là các file
    /// riêng trên repo (`files/<blob>.enc`). `Option` với cùng lý do như `db_connections`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<VaultFile>>,
}

// ---------- Crypto ----------

fn derive_key(master: &str, salt: &[u8]) -> anyhow::Result<[u8; 32]> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(master.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow::anyhow!("Argon2 lỗi: {e}"))?;
    Ok(key)
}

/// Mã hóa: envelope = MAGIC(4) | salt(16) | nonce(24) | ciphertext.
pub fn encrypt(plaintext: &[u8], master: &str) -> anyhow::Result<Vec<u8>> {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let key = derive_key(master, &salt)?;
    let cipher = XChaCha20Poly1305::new_from_slice(&key)
        .map_err(|_| anyhow::anyhow!("khởi tạo cipher thất bại"))?;
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(&XNonce::from(nonce), plaintext)
        .map_err(|_| anyhow::anyhow!("mã hóa thất bại"))?;
    let mut out = Vec::with_capacity(4 + 16 + 24 + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn decrypt(data: &[u8], master: &str) -> anyhow::Result<Vec<u8>> {
    if data.len() < 4 + 16 + 24 || &data[..4] != MAGIC {
        anyhow::bail!("vault không hợp lệ");
    }
    let salt = &data[4..20];
    let nonce = &data[20..44];
    let ct = &data[44..];
    let key = derive_key(master, salt)?;
    let cipher = XChaCha20Poly1305::new_from_slice(&key)
        .map_err(|_| anyhow::anyhow!("khởi tạo cipher thất bại"))?;
    let nonce = XNonce::try_from(nonce).map_err(|_| anyhow::anyhow!("nonce không hợp lệ"))?;
    cipher
        .decrypt(&nonce, ct)
        .map_err(|_| anyhow::anyhow!("sai master password hoặc dữ liệu hỏng"))
}

// ---------- 3-way merge theo từng record ----------

/// Bản ghi có id để merge; `ts()` = updated_at (0 nếu loại đó chưa có timestamp).
trait Record: Clone + PartialEq {
    fn rid(&self) -> &str;
    fn ts(&self) -> i64 {
        0
    }
}
impl Record for Host {
    fn rid(&self) -> &str {
        &self.id
    }
    fn ts(&self) -> i64 {
        self.updated_at
    }
}
impl Record for VaultEntry {
    fn rid(&self) -> &str {
        &self.id
    }
    fn ts(&self) -> i64 {
        self.updated_at
    }
}
impl Record for Group {
    fn rid(&self) -> &str {
        &self.id
    }
}
impl Record for SshKey {
    fn rid(&self) -> &str {
        &self.id
    }
}
impl Record for Tunnel {
    fn rid(&self) -> &str {
        &self.id
    }
}
impl Record for StorageBucket {
    fn rid(&self) -> &str {
        &self.id
    }
}
impl Record for DbConnection {
    fn rid(&self) -> &str {
        &self.id
    }
    fn ts(&self) -> i64 {
        self.updated_at
    }
}
impl Record for VaultFile {
    fn rid(&self) -> &str {
        &self.id
    }
    fn ts(&self) -> i64 {
        self.updated_at
    }
}
impl Record for DbGroup {
    fn rid(&self) -> &str {
        &self.id
    }
}

/// Merge trường tuỳ chọn (dữ liệu database): phía nào thiếu (vault của bản cũ) được
/// thay bằng base — tức "không đổi" — để không bị hiểu là đã xoá.
fn merge_opt<T: Record>(base: &Option<Vec<T>>, local: &Option<Vec<T>>, remote: &Option<Vec<T>>, conflicts: &mut Vec<String>) -> Option<Vec<T>> {
    if local.is_none() && remote.is_none() {
        return base.clone();
    }
    let empty = Vec::new();
    let b = base.as_ref().unwrap_or(&empty);
    Some(merge_vec(b, local.as_ref().unwrap_or(b), remote.as_ref().unwrap_or(b), conflicts))
}

fn merge_opt_secrets(
    base: &Option<HashMap<String, String>>,
    local: &Option<HashMap<String, String>>,
    remote: &Option<HashMap<String, String>>,
) -> Option<HashMap<String, String>> {
    if local.is_none() && remote.is_none() {
        return base.clone();
    }
    let empty = HashMap::new();
    let b = base.as_ref().unwrap_or(&empty);
    Some(merge_secrets(b, local.as_ref().unwrap_or(b), remote.as_ref().unwrap_or(b)))
}

/// Merge 3-way một danh sách record theo id.
/// base = tổ tiên chung; local/remote = hai phía. Ghi id xung đột (sửa 2 nơi) vào `conflicts`.
fn merge_vec<T: Record>(base: &[T], local: &[T], remote: &[T], conflicts: &mut Vec<String>) -> Vec<T> {
    use std::collections::BTreeMap;
    let bi: BTreeMap<&str, &T> = base.iter().map(|x| (x.rid(), x)).collect();
    let li: BTreeMap<&str, &T> = local.iter().map(|x| (x.rid(), x)).collect();
    let ri: BTreeMap<&str, &T> = remote.iter().map(|x| (x.rid(), x)).collect();

    let mut ids: Vec<&str> = bi.keys().chain(li.keys()).chain(ri.keys()).copied().collect();
    ids.sort_unstable();
    ids.dedup();

    let mut out = Vec::new();
    for id in ids {
        let b = bi.get(id).copied();
        let l = li.get(id).copied();
        let r = ri.get(id).copied();
        match (l, r) {
            (Some(l), Some(r)) => {
                if l == r {
                    out.push(l.clone());
                    continue;
                }
                let l_changed = b.map_or(true, |b| b != l);
                let r_changed = b.map_or(true, |b| b != r);
                if l_changed && !r_changed {
                    out.push(l.clone());
                } else if r_changed && !l_changed {
                    out.push(r.clone());
                } else {
                    // Sửa ở cả hai → bản mới hơn thắng (tie → local). Ghi nhận xung đột.
                    conflicts.push(id.to_string());
                    out.push(if r.ts() > l.ts() { r.clone() } else { l.clone() });
                }
            }
            (Some(l), None) => {
                // Không có ở remote: xoá ở remote hay mới thêm ở local?
                if b.is_some() {
                    if b != Some(l) {
                        // Sửa ở local nhưng xoá ở remote → giữ bản sửa (an toàn), ghi nhận.
                        conflicts.push(id.to_string());
                        out.push(l.clone());
                    } // else: không đổi + xoá ở remote → bỏ (tôn trọng xoá)
                } else {
                    out.push(l.clone()); // thêm mới ở local
                }
            }
            (None, Some(r)) => {
                if b.is_some() {
                    if b != Some(r) {
                        conflicts.push(id.to_string());
                        out.push(r.clone()); // sửa ở remote vs xoá ở local → giữ bản sửa
                    } // else: xoá ở local + remote không đổi → bỏ
                } else {
                    out.push(r.clone()); // thêm mới ở remote
                }
            }
            (None, None) => {} // đã xoá cả hai / không tồn tại
        }
    }
    out
}

/// Merge tập folder (chuỗi path). Tôn trọng cả thêm lẫn xoá.
fn merge_folders(base: &[String], local: &[String], remote: &[String]) -> Vec<String> {
    use std::collections::BTreeSet;
    let bs: BTreeSet<&str> = base.iter().map(|s| s.as_str()).collect();
    let ls: BTreeSet<&str> = local.iter().map(|s| s.as_str()).collect();
    let rs: BTreeSet<&str> = remote.iter().map(|s| s.as_str()).collect();
    let mut out: BTreeSet<&str> = ls.union(&rs).copied().collect();
    // Xoá folder có trong base nhưng bị bỏ ở ít nhất một phía (tôn trọng xoá).
    for f in &bs {
        if !ls.contains(f) || !rs.contains(f) {
            out.remove(f);
        }
    }
    out.into_iter().map(String::from).collect()
}

/// Merge map secret theo key (không có timestamp → tie ưu tiên local).
fn merge_secrets(
    base: &HashMap<String, String>,
    local: &HashMap<String, String>,
    remote: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut keys: Vec<&str> = base
        .keys()
        .chain(local.keys())
        .chain(remote.keys())
        .map(|s| s.as_str())
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let mut out = HashMap::new();
    for k in keys {
        let b = base.get(k);
        let l = local.get(k);
        let r = remote.get(k);
        match (l, r) {
            (Some(l), Some(r)) => {
                if l == r || b == Some(l) {
                    out.insert(k.to_string(), r.clone()); // remote đổi hoặc bằng nhau
                } else {
                    out.insert(k.to_string(), l.clone()); // local đổi (hoặc cả hai → ưu tiên local)
                }
            }
            (Some(l), None) => {
                if b.is_none() || b != Some(l) {
                    out.insert(k.to_string(), l.clone()); // thêm/sửa ở local (giữ)
                } // else: xoá ở remote → bỏ
            }
            (None, Some(r)) => {
                if b.is_none() || b != Some(r) {
                    out.insert(k.to_string(), r.clone());
                }
            }
            (None, None) => {}
        }
    }
    out
}

/// Merge 3-way toàn bộ Vault. base = trạng thái lần đồng bộ trước (rỗng nếu chưa có).
/// `conflicts` gom id các record bị sửa cả hai phía (đã tự resolve) — hiện chỉ dùng
/// để bỏ qua, nhưng vẫn thu thập sẵn cho tương lai.
pub fn merge_vaults(base: &Vault, local: &Vault, remote: &Vault) -> Vault {
    let mut conflicts = Vec::new();
    let mut out = Vault {
        version: local.version.max(remote.version).max(1),
        hosts: merge_vec(&base.hosts, &local.hosts, &remote.hosts, &mut conflicts),
        groups: merge_vec(&base.groups, &local.groups, &remote.groups, &mut conflicts),
        keys: merge_vec(&base.keys, &local.keys, &remote.keys, &mut conflicts),
        tunnels: merge_vec(&base.tunnels, &local.tunnels, &remote.tunnels, &mut conflicts),
        entries: merge_vec(&base.entries, &local.entries, &remote.entries, &mut conflicts),
        buckets: merge_vec(&base.buckets, &local.buckets, &remote.buckets, &mut conflicts),
        folders: merge_folders(&base.folders, &local.folders, &remote.folders),
        secrets: merge_secrets(&base.secrets, &local.secrets, &remote.secrets),
        db_connections: merge_opt(&base.db_connections, &local.db_connections, &remote.db_connections, &mut conflicts),
        db_groups: merge_opt(&base.db_groups, &local.db_groups, &remote.db_groups, &mut conflicts),
        db_secrets: merge_opt_secrets(&base.db_secrets, &local.db_secrets, &remote.db_secrets),
        files: merge_opt(&base.files, &local.files, &remote.files, &mut conflicts),
    };
    settle_files(base, local, remote, &mut out);
    out
}

/// File mà entry đã bị xoá ở một phía: file cũ thì bỏ theo entry; nhưng nếu phía kia vừa thêm /
/// thay file sau lần đồng bộ trước thì giữ lại cả entry — không để mất một key mới thêm.
fn settle_files(base: &Vault, local: &Vault, remote: &Vault, out: &mut Vault) {
    let Some(files) = out.files.take() else { return };
    let mut kept = Vec::with_capacity(files.len());
    for f in files {
        if out.entries.iter().any(|e| e.id == f.entry_id) {
            kept.push(f);
            continue;
        }
        if base.files.iter().flatten().any(|b| *b == f) {
            continue;
        }
        let Some((side, entry)) =
            [local, remote].into_iter().find_map(|v| v.entries.iter().find(|e| e.id == f.entry_id).map(|e| (v, e)))
        else {
            continue;
        };
        out.entries.push(entry.clone());
        for acc in [crate::keychain::entry_password(&f.entry_id), crate::keychain::entry_totp(&f.entry_id)] {
            if let Some(v) = side.secrets.get(&acc) {
                out.secrets.insert(acc, v.clone());
            }
        }
        kept.push(f);
    }
    out.files = Some(kept);
}

/// Vault thiếu trường `files` (bản cũ ghi) sắp được đẩy lên → điền từ nguồn khác để không làm
/// rơi danh sách file trên cloud. Chỉ lấy file của entry còn trong vault.
pub fn fill_files(vault: &mut Vault, from: &Option<Vec<VaultFile>>) {
    if vault.files.is_none() {
        let has = |id: &str| vault.entries.iter().any(|e| e.id == id);
        let files = from.as_ref().map(|fs| fs.iter().filter(|f| has(&f.entry_id)).cloned().collect());
        vault.files = files;
    }
}

/// Chặn mất dữ liệu hàng loạt: đi từ `before` sang `after` mà một loại dữ liệu có
/// ≥ 2 bản ghi bị mất sạch hoặc còn chưa tới một nửa → trả mô tả để hỏi xác nhận.
/// (Sự cố 10-01: một instance test đẩy vault gần rỗng đè lên vault thật.)
pub fn mass_loss(before: &Vault, after: &Vault) -> Option<String> {
    let rows = [
        ("hosts", before.hosts.len(), after.hosts.len()),
        ("host groups", before.groups.len(), after.groups.len()),
        ("SSH keys", before.keys.len(), after.keys.len()),
        ("tunnels", before.tunnels.len(), after.tunnels.len()),
        ("vault entries", before.entries.len(), after.entries.len()),
        ("vault folders", before.folders.len(), after.folders.len()),
        ("storage connections", before.buckets.len(), after.buckets.len()),
        // File đính kèm không tính: xoá một entry là mất cả loạt file của nó, chuyện bình thường;
        // nội dung vẫn còn trên repo và trong thùng rác của máy.
        // Thiếu trường (vault của bản cũ) = không đổi → không tính là mất.
        ("database connections", opt_len(&before.db_connections), after.db_connections.as_ref().map_or(opt_len(&before.db_connections), Vec::len)),
    ];
    let lost: Vec<String> = rows
        .iter()
        .filter(|(_, b, a)| *b >= 2 && (*a == 0 || a * 2 < *b))
        .map(|(n, b, a)| format!("{n} {b} → {a}"))
        .collect();
    (!lost.is_empty()).then(|| lost.join(", "))
}

fn opt_len<T>(v: &Option<Vec<T>>) -> usize {
    v.as_ref().map_or(0, Vec::len)
}

/// Số lượng từng loại dữ liệu (hiển thị khi xem lịch sử / khôi phục).
#[derive(Serialize)]
pub struct VaultSummary {
    pub hosts: usize,
    pub groups: usize,
    pub keys: usize,
    pub tunnels: usize,
    pub entries: usize,
    pub folders: usize,
    pub buckets: usize,
    pub secrets: usize,
    pub db_connections: usize,
    pub files: usize,
    pub host_labels: Vec<String>,
}

impl Vault {
    pub fn summary(&self) -> VaultSummary {
        let mut host_labels: Vec<String> = self.hosts.iter().map(|h| h.label.clone()).collect();
        host_labels.sort_by_key(|l| l.to_lowercase());
        VaultSummary {
            hosts: self.hosts.len(),
            groups: self.groups.len(),
            keys: self.keys.len(),
            tunnels: self.tunnels.len(),
            entries: self.entries.len(),
            folders: self.folders.len(),
            buckets: self.buckets.len(),
            secrets: self.secrets.len() + self.db_secrets.as_ref().map_or(0, HashMap::len),
            db_connections: opt_len(&self.db_connections),
            files: opt_len(&self.files),
            host_labels,
        }
    }
}

// ---------- GitHub Contents API ----------

/// Tách "owner/repo".
pub fn parse_repo(repo: &str) -> anyhow::Result<(String, String)> {
    let mut it = repo.trim().splitn(2, '/');
    match (it.next(), it.next()) {
        (Some(o), Some(r)) if !o.is_empty() && !r.is_empty() => Ok((o.to_string(), r.to_string())),
        _ => anyhow::bail!("repo phải dạng owner/repo"),
    }
}

/// Địa chỉ GitHub API. Bản build thường luôn là api.github.com; chỉ test mới trỏ
/// sang server giả (không cho đổi bằng biến môi trường trên máy người dùng).
#[cfg(not(test))]
fn api_base() -> String {
    "https://api.github.com".to_string()
}
#[cfg(test)]
pub static TEST_API_BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
#[cfg(test)]
fn api_base() -> String {
    TEST_API_BASE.get().cloned().unwrap_or_else(|| "https://api.github.com".to_string())
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

/// Lấy vault.enc: trả về (nội dung file base64 GitHub, sha) hoặc None nếu chưa có.
pub async fn get_vault(
    pat: &str,
    owner: &str,
    repo: &str,
) -> anyhow::Result<Option<(String, String)>> {
    let Some(sha) = file_sha(pat, owner, repo, VAULT_PATH).await? else { return Ok(None) };
    let content = get_blob(pat, owner, repo, &sha).await?;
    Ok(Some((content, sha)))
}

/// Đường dẫn trên repo của nội dung một file đính kèm.
pub fn file_path(blob: &str) -> String {
    format!("files/{blob}.enc")
}

/// Tải bản mã của một file đính kèm (None = repo không có).
pub async fn get_file(pat: &str, owner: &str, repo: &str, blob: &str) -> anyhow::Result<Option<Vec<u8>>> {
    use base64::Engine;
    let Some(sha) = file_sha(pat, owner, repo, &file_path(blob)).await? else { return Ok(None) };
    let b64 = get_blob(pat, owner, repo, &sha).await?;
    Ok(Some(base64::engine::general_purpose::STANDARD.decode(b64)?))
}

/// Đẩy bản mã của một file đính kèm. Blob không bao giờ đổi nên đã có sẵn trên repo = xong.
pub async fn put_file(pat: &str, owner: &str, repo: &str, blob: &str, data: &[u8]) -> anyhow::Result<()> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(data);
    match put_path(pat, owner, repo, &file_path(blob), &b64, None, "Termez vault file").await {
        Ok(_) => Ok(()),
        // Lần trước đẩy xong nhưng bị ngắt trước khi kịp ghi nhận.
        Err(err) => match file_sha(pat, owner, repo, &file_path(blob)).await {
            Ok(Some(_)) => Ok(()),
            _ => Err(err),
        },
    }
}

async fn file_sha(pat: &str, owner: &str, repo: &str, path: &str) -> anyhow::Result<Option<String>> {
    let url = format!("{}/repos/{owner}/{repo}/contents/{path}", api_base());
    let resp = client()
        .get(&url)
        .header("Authorization", format!("Bearer {pat}"))
        .header("User-Agent", "Termez")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?;
    if resp.status().as_u16() == 404 {
        return Ok(None);
    }
    if !resp.status().is_success() {
        let s = resp.status();
        anyhow::bail!("GitHub GET lỗi {}: {}", s, resp.text().await.unwrap_or_default());
    }
    let j: serde_json::Value = resp.json().await?;
    Ok(Some(j["sha"].as_str().unwrap_or("").to_string()))
}

/// Đọc nội dung vault theo blob sha (base64).
///
/// KHÔNG lấy `content` của Contents API: GitHub đoán bảng mã của file rồi chuyển sang UTF-8, nên
/// bản mã ngẫu nhiên bị đoán nhầm là UTF-16 sẽ trả về sai byte và không giải mã được. Contents
/// API cũng bỏ trống `content` với file trên 1 MB. Blob API luôn trả đúng từng byte.
async fn get_blob(pat: &str, owner: &str, repo: &str, sha: &str) -> anyhow::Result<String> {
    let url = format!("{}/repos/{owner}/{repo}/git/blobs/{sha}", api_base());
    let resp = gh(&url, pat).send().await?;
    if !resp.status().is_success() {
        let s = resp.status();
        anyhow::bail!("GitHub GET lỗi {}: {}", s, resp.text().await.unwrap_or_default());
    }
    let j: serde_json::Value = resp.json().await?;
    Ok(j["content"].as_str().unwrap_or("").replace(['\n', '\r'], ""))
}

/// Đẩy vault.enc (tạo hoặc cập nhật). `content_b64` là base64 của bytes file.
pub async fn put_vault(
    pat: &str,
    owner: &str,
    repo: &str,
    content_b64: &str,
    sha: Option<String>,
    message: &str,
) -> anyhow::Result<String> {
    put_path(pat, owner, repo, VAULT_PATH, content_b64, sha, message).await
}

async fn put_path(
    pat: &str,
    owner: &str,
    repo: &str,
    path: &str,
    content_b64: &str,
    sha: Option<String>,
    message: &str,
) -> anyhow::Result<String> {
    let url = format!("{}/repos/{owner}/{repo}/contents/{path}", api_base());
    let mut body = serde_json::json!({ "message": message, "content": content_b64 });
    if let Some(s) = sha {
        body["sha"] = serde_json::Value::String(s);
    }
    let resp = client()
        .put(&url)
        .header("Authorization", format!("Bearer {pat}"))
        .header("User-Agent", "Termez")
        .header("Accept", "application/vnd.github+json")
        .json(&body)
        .send()
        .await?;
    if !resp.status().is_success() {
        let s = resp.status();
        anyhow::bail!("GitHub PUT lỗi {}: {}", s, resp.text().await.unwrap_or_default());
    }
    // Trả về sha mới của file (để làm mốc đồng bộ).
    let j: serde_json::Value = resp.json().await.unwrap_or_default();
    Ok(j["content"]["sha"].as_str().unwrap_or("").to_string())
}

/// Một phiên bản vault.enc trong lịch sử repo.
#[derive(Serialize)]
pub struct VaultVersion {
    pub commit: String,
    /// ISO-8601 (UTC).
    pub date: String,
    pub message: String,
}

fn gh(url: &str, pat: &str) -> reqwest::RequestBuilder {
    client()
        .get(url)
        .header("Authorization", format!("Bearer {pat}"))
        .header("User-Agent", "Termez")
        .header("Accept", "application/vnd.github+json")
}

/// Các commit đã thay đổi vault.enc (mới nhất trước).
pub async fn list_versions(pat: &str, owner: &str, repo: &str) -> anyhow::Result<Vec<VaultVersion>> {
    let url = format!("{}/repos/{owner}/{repo}/commits?path={VAULT_PATH}&per_page=60", api_base());
    let resp = gh(&url, pat).send().await?;
    if !resp.status().is_success() {
        let s = resp.status();
        anyhow::bail!("GitHub GET lỗi {}: {}", s, resp.text().await.unwrap_or_default());
    }
    let list: Vec<serde_json::Value> = resp.json().await?;
    Ok(list
        .iter()
        .map(|c| VaultVersion {
            commit: c["sha"].as_str().unwrap_or("").to_string(),
            date: c["commit"]["committer"]["date"].as_str().unwrap_or("").to_string(),
            message: c["commit"]["message"].as_str().unwrap_or("").to_string(),
        })
        .collect())
}

/// Nội dung vault.enc (base64) tại một commit.
pub async fn get_vault_at(pat: &str, owner: &str, repo: &str, commit: &str) -> anyhow::Result<String> {
    if !commit.chars().all(|c| c.is_ascii_hexdigit()) || commit.len() < 7 {
        anyhow::bail!("commit không hợp lệ");
    }
    let url = format!("{}/repos/{owner}/{repo}/contents/{VAULT_PATH}?ref={commit}", api_base());
    let resp = gh(&url, pat).send().await?;
    if !resp.status().is_success() {
        let s = resp.status();
        anyhow::bail!("GitHub GET lỗi {}: {}", s, resp.text().await.unwrap_or_default());
    }
    let j: serde_json::Value = resp.json().await?;
    get_blob(pat, owner, repo, j["sha"].as_str().unwrap_or("")).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mass_loss_flags_wipes_not_small_edits() {
        let host = |id: &str| crate::db::Host {
            id: id.into(),
            group_id: None,
            label: id.into(),
            address: "h".into(),
            port: 22,
            username: "u".into(),
            auth_type: "password".into(),
            password: None,
            private_key_path: None,
            passphrase: None,
            key_id: None,
            startup_snippet: None,
            keepalive: 0,
            term_theme: None,
            font_size: None,
            proxy_type: None,
            proxy_host: None,
            proxy_port: None,
            proxy_username: None,
            jump_host_id: None,
            proxy_command: None,
            created_at: 0,
            updated_at: 0,
        };
        let with = |n: usize| Vault { hosts: (0..n).map(|i| host(&i.to_string())).collect(), ..Default::default() };
        assert!(mass_loss(&with(8), &with(0)).is_some(), "8 → 0 phải bị chặn");
        assert!(mass_loss(&with(8), &with(2)).is_some(), "8 → 2 phải bị chặn");
        assert!(mass_loss(&with(8), &with(7)).is_none(), "xoá 1 host là bình thường");
        assert!(mass_loss(&with(8), &with(4)).is_none(), "còn đúng một nửa — chưa chặn");
        assert!(mass_loss(&with(1), &with(0)).is_none(), "xoá host duy nhất — không hỏi");
        assert!(mass_loss(&with(0), &with(5)).is_none(), "thêm thì không sao");
    }

    fn dbc(id: &str, name: &str, t: i64) -> DbConnection {
        DbConnection {
            id: id.into(),
            name: name.into(),
            kind: "mysql".into(),
            host: "h".into(),
            port: 3306,
            username: "u".into(),
            database: None,
            ssh_host_id: None,
            ssl_mode: "prefer".into(),
            read_only: false,
            options: None,
            group_id: None,
            created_at: 0,
            updated_at: t,
        }
    }
    fn names(v: &Vault) -> Vec<String> {
        let mut n: Vec<String> = v.db_connections.iter().flatten().map(|c| c.name.clone()).collect();
        n.sort();
        n
    }

    /// Vault do bản cũ (chưa biết database) ghi: thiếu trường → không được hiểu là xoá.
    #[test]
    fn vault_from_old_client_keeps_db_connections() {
        let sec = |v: &str| Some(HashMap::from([("dbpass:a".to_string(), v.to_string())]));
        let base = Vault { db_connections: Some(vec![dbc("a", "A", 1)]), db_secrets: sec("pw"), ..Default::default() };
        let local = Vault {
            db_connections: Some(vec![dbc("a", "A2", 2), dbc("b", "B", 2)]),
            db_secrets: sec("pw2"),
            ..Default::default()
        };
        let old_remote = Vault::default(); // không có trường db_*
        let m = merge_vaults(&base, &local, &old_remote);
        assert_eq!(names(&m), ["A2", "B"]);
        assert_eq!(m.db_secrets, sec("pw2"));
        assert!(mass_loss(&local, &old_remote).is_none(), "thiếu trường không phải mất dữ liệu");

        // Giữa hai bản mới: xoá thật vẫn được tôn trọng.
        let remote = Vault { db_connections: Some(vec![]), db_secrets: Some(HashMap::new()), ..Default::default() };
        let m = merge_vaults(&base, &base, &remote);
        assert!(names(&m).is_empty());
        assert_eq!(m.db_secrets, Some(HashMap::new()));

        // Lần sync đầu sau khi nâng cấp (base của bản cũ không có trường) → gộp hai phía.
        let m = merge_vaults(&Vault::default(), &local, &Vault { db_connections: Some(vec![dbc("c", "C", 1)]), ..Default::default() });
        assert_eq!(names(&m), ["A2", "B", "C"]);
    }

    #[test]
    fn db_fields_absent_in_json_when_unset() {
        let json = serde_json::to_string(&Vault::default()).unwrap();
        assert!(!json.contains("db_"), "{json}");
        let v: Vault = serde_json::from_str(r#"{"version":1,"hosts":[],"groups":[],"keys":[],"tunnels":[],"secrets":{}}"#).unwrap();
        assert!(v.db_connections.is_none() && v.db_secrets.is_none());
        let with = Vault { db_connections: Some(vec![dbc("a", "A", 1)]), ..Default::default() };
        let back: Vault = serde_json::from_str(&serde_json::to_string(&with).unwrap()).unwrap();
        assert!(back == with);
    }

    #[test]
    fn mass_loss_counts_db_connections() {
        let three = Vault { db_connections: Some((0..3).map(|i| dbc(&i.to_string(), "x", 0)).collect()), ..Default::default() };
        assert!(mass_loss(&three, &Vault { db_connections: Some(vec![]), ..Default::default() }).is_some());
        assert!(mass_loss(&three, &Vault::default()).is_none());
    }

    fn vf(id: &str, entry: &str, blob: &str) -> VaultFile {
        VaultFile {
            id: id.into(),
            entry_id: entry.into(),
            path: "k.pem".into(),
            size: 1,
            blob: blob.into(),
            key: "k".into(),
            created_at: 1,
            updated_at: 1,
        }
    }
    fn ent(id: &str) -> VaultEntry {
        serde_json::from_value(serde_json::json!({
            "id": id, "title": id, "has_totp": 0, "created_at": 1, "updated_at": 1
        }))
        .unwrap()
    }

    #[test]
    fn files_survive_old_clients_and_follow_entry_deletion() {
        let v = |entries: Vec<VaultEntry>, files: Option<Vec<VaultFile>>| Vault { entries, files, ..Default::default() };
        let base = v(vec![ent("a"), ent("b")], Some(vec![vf("1", "a", "x"), vf("2", "b", "y")]));
        assert!(!serde_json::to_string(&Vault::default()).unwrap().contains("files"));

        // Bản cũ ghi vault: thiếu trường → giữ nguyên.
        let old = v(vec![ent("a"), ent("b")], None);
        assert!(merge_vaults(&base, &base, &old).files == base.files);
        // Bản cũ xoá entry b → file của b đi theo.
        let old = v(vec![ent("a")], None);
        assert_eq!(merge_vaults(&base, &base, &old).files.unwrap().len(), 1);

        // Máy này thêm key vào b trong khi máy kia xoá b → giữ entry, mật khẩu và key mới.
        let acc = crate::keychain::entry_password("b");
        let mut local = base.clone();
        local.files.as_mut().unwrap().push(vf("3", "b", "z"));
        local.secrets.insert(acc.clone(), "pw".into());
        let mut b2 = base.clone();
        b2.secrets.insert(acc.clone(), "pw".into());
        let remote = v(vec![ent("a")], Some(vec![vf("1", "a", "x")]));
        let m = merge_vaults(&b2, &local, &remote);
        assert!(m.entries.iter().any(|e| e.id == "b"));
        assert_eq!(m.secrets.get(&acc).map(String::as_str), Some("pw"));
        let mut ids: Vec<_> = m.files.unwrap().into_iter().map(|f| f.id).collect();
        ids.sort();
        assert_eq!(ids, ["1", "3"]);

        let mut restored = v(vec![ent("a")], None);
        fill_files(&mut restored, &base.files);
        assert_eq!(restored.files.unwrap().len(), 1, "chỉ điền file của entry còn tồn tại");
    }

    #[test]
    fn crypto_roundtrip() {
        let data = b"hosts + secrets json";
        let enc = encrypt(data, "correct horse battery").unwrap();
        assert_ne!(&enc[4..], data); // đã mã hóa
        let dec = decrypt(&enc, "correct horse battery").unwrap();
        assert_eq!(dec, data);
        assert!(decrypt(&enc, "wrong password").is_err());
    }

    #[test]
    fn parse_repo_ok() {
        assert_eq!(parse_repo("me/vault").unwrap(), ("me".into(), "vault".into()));
        assert!(parse_repo("noslash").is_err());
    }

    // ---- merge 3-way ----
    #[derive(Clone, PartialEq, Debug)]
    struct Rec {
        id: String,
        v: i32,
        t: i64,
    }
    impl Record for Rec {
        fn rid(&self) -> &str {
            &self.id
        }
        fn ts(&self) -> i64 {
            self.t
        }
    }
    fn rec(id: &str, v: i32, t: i64) -> Rec {
        Rec { id: id.into(), v, t }
    }
    fn ids(v: &[Rec]) -> Vec<(&str, i32)> {
        let mut o: Vec<(&str, i32)> = v.iter().map(|r| (r.id.as_str(), r.v)).collect();
        o.sort();
        o
    }

    #[test]
    fn merge_adds_from_both_sides() {
        let base: Vec<Rec> = vec![];
        let local = vec![rec("a", 1, 1)];
        let remote = vec![rec("b", 1, 1)];
        let mut c = vec![];
        let out = merge_vec(&base, &local, &remote, &mut c);
        assert_eq!(ids(&out), vec![("a", 1), ("b", 1)]);
        assert!(c.is_empty());
    }

    #[test]
    fn merge_one_sided_edit_wins_without_conflict() {
        let base = vec![rec("a", 1, 1)];
        let local = vec![rec("a", 2, 2)]; // sửa ở local
        let remote = vec![rec("a", 1, 1)]; // remote không đổi
        let mut c = vec![];
        let out = merge_vec(&base, &local, &remote, &mut c);
        assert_eq!(ids(&out), vec![("a", 2)]);
        assert!(c.is_empty());
    }

    #[test]
    fn merge_both_edited_newer_ts_wins_and_reports() {
        let base = vec![rec("a", 1, 1)];
        let local = vec![rec("a", 2, 5)];
        let remote = vec![rec("a", 3, 9)]; // mới hơn
        let mut c = vec![];
        let out = merge_vec(&base, &local, &remote, &mut c);
        assert_eq!(ids(&out), vec![("a", 3)]);
        assert_eq!(c, vec!["a".to_string()]);
    }

    #[test]
    fn merge_honors_delete() {
        let base = vec![rec("a", 1, 1), rec("b", 1, 1)];
        let local = vec![rec("a", 1, 1)]; // xoá b ở local
        let remote = vec![rec("a", 1, 1), rec("b", 1, 1)]; // remote giữ b, không đổi
        let mut c = vec![];
        let out = merge_vec(&base, &local, &remote, &mut c);
        assert_eq!(ids(&out), vec![("a", 1)]); // b bị xoá
        assert!(c.is_empty());
    }

    #[test]
    fn merge_edit_vs_delete_keeps_edit() {
        let base = vec![rec("a", 1, 1)];
        let local = vec![rec("a", 5, 9)]; // sửa ở local
        let remote: Vec<Rec> = vec![]; // xoá ở remote
        let mut c = vec![];
        let out = merge_vec(&base, &local, &remote, &mut c);
        assert_eq!(ids(&out), vec![("a", 5)]);
        assert_eq!(c, vec!["a".to_string()]);
    }

    #[test]
    fn merge_folders_add_and_delete() {
        let base = vec!["k".to_string(), "gone".to_string()];
        let local = vec!["k".to_string(), "L".to_string()]; // thêm L, xoá gone
        let remote = vec!["k".to_string(), "gone".to_string(), "R".to_string()]; // thêm R
        let mut out = merge_folders(&base, &local, &remote);
        out.sort();
        assert_eq!(out, vec!["L".to_string(), "R".to_string(), "k".to_string()]);
    }
}
