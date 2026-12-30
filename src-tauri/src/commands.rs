use crate::conn::{AuthMethod, JumpConfig, ProxyConfig};
use crate::db::{self, Group, Host, HostInput, SshKey, Tunnel, TunnelInput, VaultEntry, VaultEntryInput};
use crate::keychain;
use crate::keys;
use crate::sftp::{FileEntry, SftpManager};
use crate::ssh::SshManager;
use crate::sync;
use crate::tunnel::{TunnelManager, TunnelSpec};
use crate::vaultfiles;
use base64::Engine;
use sqlx::SqlitePool;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

/// State toàn cục của app: DB pool + phiên SSH + phiên SFTP + tunnel.
pub struct AppState {
    pub db: SqlitePool,
    pub ssh: SshManager,
    pub sftp: Arc<SftpManager>,
    pub tunnels: Arc<TunnelManager>,
    /// debounce handle cho auto-sync
    pub autosync: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    /// Có thay đổi cục bộ chưa đẩy lên remote (để phát hiện conflict).
    pub dirty: Arc<std::sync::atomic::AtomicBool>,
    pub monitor: Arc<crate::monitor::MonitorManager>,
    /// File lưu "base vault" (trạng thái lần đồng bộ trước) cho merge 3-way.
    pub sync_base_path: std::path::PathBuf,
    /// Phiên database đang mở (mục Databases).
    pub dbc: Arc<crate::dbclient::DbManager>,
    /// Auto-sync tạm dừng vì bị chặn (mất dữ liệu hàng loạt) — chờ người dùng quyết.
    pub sync_paused: Arc<std::sync::atomic::AtomicBool>,
}

/// Dựng chuỗi jump host từ `jump_host_id` (đệ quy, có chặn vòng lặp).
fn resolve_jump<'a>(
    db: &'a SqlitePool,
    host: &'a Host,
    depth: u8,
) -> Pin<Box<dyn Future<Output = R<Option<Box<JumpConfig>>>> + Send + 'a>> {
    Box::pin(async move {
        if depth > 8 {
            return Ok(None);
        }
        let Some(jid) = host.jump_host_id.clone() else {
            return Ok(None);
        };
        let jhost = db::get_host(db, &jid).await.map_err(|err| {
            if err.to_string().contains("no rows") {
                format!("The jump host of \"{}\" no longer exists — edit the host and pick another jump host.", host.label)
            } else {
                err.to_string()
            }
        })?;
        let auth = resolve_auth(&jhost)?;
        let proxy = resolve_proxy(&jhost)?;
        let inner = resolve_jump(db, &jhost, depth + 1).await?;
        Ok(Some(Box::new(JumpConfig {
            address: jhost.address.clone(),
            port: jhost.port as u16,
            username: jhost.username.clone(),
            auth,
            proxy,
            jump: inner,
        })))
    })
}

/// Dựng AuthMethod từ host (lấy secret từ keychain). Dùng cho cả terminal & SFTP.
fn resolve_auth(host: &Host) -> R<AuthMethod> {
    match host.auth_type.as_str() {
        "password" => {
            let pw = keychain::get_secret(&keychain::host_password(&host.id))
                .map_err(e)?
                .ok_or_else(|| "Chưa lưu mật khẩu cho host này".to_string())?;
            Ok(AuthMethod::Password(pw))
        }
        "key" => {
            if let Some(kid) = &host.key_id {
                let pem = keychain::get_secret(&keychain::key_secret(kid))
                    .map_err(e)?
                    .ok_or_else(|| "Không tìm thấy private key trong keychain".to_string())?;
                let passphrase = keychain::get_secret(&keychain::key_passphrase(kid)).map_err(e)?;
                Ok(AuthMethod::Key { pem, passphrase })
            } else if let Some(path) = &host.private_key_path {
                let pem = std::fs::read_to_string(expand_tilde(path))
                    .map_err(|err| format!("đọc key file lỗi: {err}"))?;
                // Passphrase cho key file (nếu có) lấy từ ô password đã lưu.
                let passphrase = keychain::get_secret(&keychain::host_password(&host.id)).map_err(e)?;
                Ok(AuthMethod::Key { pem, passphrase })
            } else {
                Err("Host dùng key nhưng chưa chọn key".into())
            }
        }
        other => Err(format!("auth_type '{other}' chưa hỗ trợ")),
    }
}

/// Dựng ProxyConfig từ host (mật khẩu proxy lấy từ keychain).
fn resolve_proxy(host: &Host) -> R<Option<ProxyConfig>> {
    match host.proxy_type.as_deref() {
        Some(kind) if !kind.is_empty() && kind != "none" => {
            let phost = host
                .proxy_host
                .clone()
                .ok_or_else(|| "Proxy thiếu địa chỉ".to_string())?;
            let port = host.proxy_port.unwrap_or(1080) as u16;
            let password = keychain::get_secret(&keychain::proxy_password(&host.id)).map_err(e)?;
            Ok(Some(ProxyConfig {
                kind: kind.to_string(),
                host: phost,
                port,
                username: host.proxy_username.clone(),
                password,
            }))
        }
        _ => Ok(None),
    }
}

/// Dựng AuthMethod từ form (test trước khi lưu): ưu tiên mật khẩu/passphrase vừa
/// nhập; nếu để trống và đang sửa host cũ thì lấy lại từ keychain.
fn auth_from_input(input: &HostInput) -> R<AuthMethod> {
    let typed = input.password.clone().filter(|p| !p.is_empty());
    match input.auth_type.as_str() {
        "password" => {
            let pw = typed
                .or_else(|| {
                    input
                        .id
                        .as_ref()
                        .and_then(|id| keychain::get_secret(&keychain::host_password(id)).ok().flatten())
                })
                .ok_or_else(|| "Chưa nhập mật khẩu".to_string())?;
            Ok(AuthMethod::Password(pw))
        }
        "key" => {
            // passphrase key: ô password mới nhập, hoặc keychain của host cũ.
            let passphrase = typed.or_else(|| {
                input
                    .id
                    .as_ref()
                    .and_then(|id| keychain::get_secret(&keychain::host_password(id)).ok().flatten())
            });
            if let Some(kid) = &input.key_id {
                let pem = keychain::get_secret(&keychain::key_secret(kid))
                    .map_err(e)?
                    .ok_or_else(|| "Không tìm thấy private key trong keychain".to_string())?;
                let kpass = keychain::get_secret(&keychain::key_passphrase(kid))
                    .map_err(e)?
                    .or(passphrase);
                Ok(AuthMethod::Key { pem, passphrase: kpass })
            } else if let Some(path) = input.private_key_path.clone().filter(|p| !p.is_empty()) {
                let pem = std::fs::read_to_string(expand_tilde(&path))
                    .map_err(|err| format!("đọc key file lỗi: {err}"))?;
                Ok(AuthMethod::Key { pem, passphrase })
            } else {
                Err("Host dùng key nhưng chưa chọn key".into())
            }
        }
        other => Err(format!("auth_type '{other}' chưa hỗ trợ")),
    }
}

/// Dựng ProxyConfig từ form (mật khẩu proxy: vừa nhập hoặc keychain của host cũ).
fn proxy_from_input(input: &HostInput) -> R<Option<ProxyConfig>> {
    match input.proxy_type.as_deref() {
        Some(kind) if !kind.is_empty() && kind != "none" => {
            let phost = input
                .proxy_host
                .clone()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Proxy thiếu địa chỉ".to_string())?;
            let port = input.proxy_port.unwrap_or(1080) as u16;
            let password = input.proxy_password.clone().filter(|p| !p.is_empty()).or_else(|| {
                input
                    .id
                    .as_ref()
                    .and_then(|id| keychain::get_secret(&keychain::proxy_password(id)).ok().flatten())
            });
            Ok(Some(ProxyConfig {
                kind: kind.to_string(),
                host: phost,
                port,
                username: input.proxy_username.clone(),
                password,
            }))
        }
        _ => Ok(None),
    }
}

/// Test kết nối tới server bằng giá trị đang nhập trong form (chưa lưu).
#[tauri::command]
pub async fn ssh_test(state: State<'_, AppState>, input: HostInput) -> R<String> {
    let address = input.address.trim().to_string();
    if address.is_empty() {
        return Err("Chưa nhập địa chỉ".into());
    }
    let username = input.username.trim().to_string();
    let port = input.port as u16;
    let auth = auth_from_input(&input)?;
    let proxy = proxy_from_input(&input)?;
    // Jump host phải là host đã lưu → dùng secret trong keychain của nó.
    let jump = if let Some(jid) = &input.jump_host_id {
        let jhost = db::get_host(&state.db, jid).await.map_err(e)?;
        let jauth = resolve_auth(&jhost)?;
        let jproxy = resolve_proxy(&jhost)?;
        let inner = resolve_jump(&state.db, &jhost, 1).await?;
        Some(Box::new(JumpConfig {
            address: jhost.address.clone(),
            port: jhost.port as u16,
            username: jhost.username.clone(),
            auth: jauth,
            proxy: jproxy,
            jump: inner,
        }))
    } else {
        None
    };
    let expected = db::get_known_host(&state.db, &address, port)
        .await
        .map_err(e)?
        .map(|k| k.fingerprint);
    let proxy_command = input.proxy_command.clone().filter(|s| !s.is_empty());
    let conn = crate::conn::connect_authenticated(
        &address, port, &username, auth, false, proxy, jump, expected, false, proxy_command,
    )
    .await
    .map_err(|err| {
        if err.to_string().starts_with("HOSTKEY\t") {
            "Host key đã đổi — mở terminal tới host này để xác minh trước.".to_string()
        } else {
            err.to_string()
        }
    })?;
    drop(conn); // đóng ngay, chỉ cần biết kết nối + xác thực OK
    Ok(format!("Kết nối tới {username}@{address}:{port} thành công."))
}

type R<T> = Result<T, String>;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs_home() {
            return format!("{home}/{rest}");
        }
    }
    path.to_string()
}

fn dirs_home() -> Option<String> {
    std::env::var("HOME").ok()
}

// ----- Groups -----

#[tauri::command]
pub async fn get_groups(state: State<'_, AppState>) -> R<Vec<Group>> {
    db::list_groups(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn create_group(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    parent_id: Option<String>,
) -> R<Group> {
    let g = db::create_group(&state.db, &name, parent_id).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(g)
}

#[tauri::command]
pub async fn delete_group(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    db::delete_group(&state.db, &id).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

// ----- Hosts -----

#[tauri::command]
pub async fn get_hosts(state: State<'_, AppState>) -> R<Vec<Host>> {
    db::list_hosts(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn upsert_host(app: AppHandle, state: State<'_, AppState>, mut input: HostInput) -> R<Host> {
    // Tách secret ra khỏi input để KHÔNG ghi plaintext vào SQLite.
    let password = input.password.take();
    let proxy_password = input.proxy_password.take();

    let host = db::upsert_host(&state.db, input).await.map_err(e)?;

    // Lưu mật khẩu vào keychain (chỉ khi có nhập; để trống khi sửa = giữ nguyên).
    // Lưu cho MỌI auth type: dùng làm mật khẩu đăng nhập, hoặc passphrase cho key file.
    if let Some(pw) = password {
        if !pw.is_empty() {
            keychain::set_secret(&keychain::host_password(&host.id), &pw).map_err(e)?;
        }
    }
    if let Some(pp) = proxy_password {
        if !pp.is_empty() {
            keychain::set_secret(&keychain::proxy_password(&host.id), &pp).map_err(e)?;
        }
    }
    schedule_autosync(app, &state);
    Ok(host)
}

/// Resolve auth/proxy/jump/hostkey rồi mở kết nối SSH tới host (dùng cho monitor).
async fn resolve_connect(db: &SqlitePool, host: &Host, strict: bool) -> R<crate::conn::Connection> {
    let auth = resolve_auth(host)?;
    let proxy = resolve_proxy(host)?;
    let jump = resolve_jump(db, host, 0).await?;
    let expected = db::get_known_host(db, &host.address, host.port as u16)
        .await
        .map_err(e)?
        .map(|k| k.fingerprint);
    crate::conn::connect_authenticated(
        &host.address,
        host.port as u16,
        &host.username,
        auth,
        true,
        proxy,
        jump,
        expected,
        strict,
        host.proxy_command.clone(),
    )
    .await
    .map_err(|err| {
        if err.to_string().starts_with("HOSTKEY\t") {
            "Host key changed — open a terminal to this host to verify it.".to_string()
        } else {
            err.to_string()
        }
    })
}

#[tauri::command]
pub async fn monitor_start(app: AppHandle, state: State<'_, AppState>, host_id: String) -> R<()> {
    let host = db::get_host(&state.db, &host_id).await.map_err(e)?;
    let conn = resolve_connect(&state.db, &host, false).await?;
    state.monitor.start(app, host_id, Arc::new(conn)).await;
    Ok(())
}

#[tauri::command]
pub async fn monitor_stop(state: State<'_, AppState>, host_id: String) -> R<()> {
    state.monitor.stop(&host_id).await;
    Ok(())
}

#[tauri::command]
pub async fn delete_host(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    keychain::delete_secret(&keychain::host_password(&id)).ok();
    keychain::delete_secret(&keychain::proxy_password(&id)).ok();
    db::delete_host(&state.db, &id).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

struct SshBlock {
    alias: String,
    hostname: Option<String>,
    user: Option<String>,
    port: Option<i64>,
    identity_file: Option<String>,
    proxy_command: Option<String>,
}

fn parse_ssh_config(content: &str) -> Vec<SshBlock> {
    let mut out = Vec::new();
    let mut cur: Option<SshBlock> = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once(char::is_whitespace) else { continue };
        let val = val.trim().trim_start_matches('=').trim();
        match key.to_lowercase().as_str() {
            "host" => {
                if let Some(b) = cur.take() {
                    if !b.alias.is_empty() {
                        out.push(b);
                    }
                }
                let alias = val
                    .split_whitespace()
                    .find(|p| !p.contains('*') && !p.contains('?'))
                    .unwrap_or("")
                    .to_string();
                cur = Some(SshBlock {
                    alias,
                    hostname: None,
                    user: None,
                    port: None,
                    identity_file: None,
                    proxy_command: None,
                });
            }
            other => {
                if let Some(b) = cur.as_mut() {
                    match other {
                        "hostname" => b.hostname = Some(val.to_string()),
                        "user" => b.user = Some(val.to_string()),
                        "port" => b.port = val.parse().ok(),
                        "identityfile" => b.identity_file = Some(val.to_string()),
                        "proxycommand" => b.proxy_command = Some(val.to_string()),
                        _ => {}
                    }
                }
            }
        }
    }
    if let Some(b) = cur.take() {
        if !b.alias.is_empty() {
            out.push(b);
        }
    }
    out.into_iter().filter(|b| !b.alias.is_empty()).collect()
}

/// Import các host từ ~/.ssh/config (bao gồm ProxyCommand cho Cloudflare Tunnel).
#[tauri::command]
pub async fn import_ssh_config(app: AppHandle, state: State<'_, AppState>) -> R<String> {
    let home = std::env::var("HOME").map_err(|_| "Không tìm thấy HOME".to_string())?;
    let path = format!("{home}/.ssh/config");
    let content = std::fs::read_to_string(&path).map_err(|err| format!("Không đọc được {path}: {err}"))?;
    let expand = |p: String| -> Option<String> {
        Some(if let Some(rest) = p.strip_prefix("~/") {
            format!("{home}/{rest}")
        } else {
            p
        })
    };
    let existing: std::collections::HashSet<String> = db::list_hosts(&state.db)
        .await
        .map_err(e)?
        .into_iter()
        .map(|h| h.label)
        .collect();
    let mut count = 0;
    for b in parse_ssh_config(&content) {
        if existing.contains(&b.alias) {
            continue;
        }
        let auth_type = if b.identity_file.is_some() { "key" } else { "password" };
        let input = HostInput {
            id: None,
            group_id: None,
            label: b.alias.clone(),
            address: b.hostname.unwrap_or_else(|| b.alias.clone()),
            port: b.port.unwrap_or(22),
            username: b.user.unwrap_or_else(|| "root".into()),
            auth_type: auth_type.into(),
            password: None,
            private_key_path: b.identity_file.and_then(expand),
            passphrase: None,
            key_id: None,
            startup_snippet: None,
            keepalive: false,
            term_theme: None,
            font_size: None,
            proxy_type: None,
            proxy_host: None,
            proxy_port: None,
            proxy_username: None,
            jump_host_id: None,
            proxy_command: b.proxy_command,
            proxy_password: None,
        };
        db::upsert_host(&state.db, input).await.map_err(e)?;
        count += 1;
    }
    schedule_autosync(app, &state);
    Ok(format!("Imported {count} host(s) from ~/.ssh/config"))
}

// ----- SSH keys -----

#[tauri::command]
pub async fn get_keys(state: State<'_, AppState>) -> R<Vec<SshKey>> {
    db::list_keys(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn generate_key(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    algorithm: String,
    passphrase: Option<String>,
) -> R<SshKey> {
    let info = keys::generate(&algorithm, passphrase.as_deref(), &name).map_err(e)?;
    let k = store_key(&state.db, &name, &info, passphrase).await?;
    schedule_autosync(app, &state);
    Ok(k)
}

#[tauri::command]
pub async fn import_key(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    private_key: String,
    passphrase: Option<String>,
) -> R<SshKey> {
    let info = keys::inspect(&private_key, passphrase.as_deref()).map_err(e)?;
    let k = store_key(&state.db, &name, &info, passphrase).await?;
    schedule_autosync(app, &state);
    Ok(k)
}

async fn store_key(
    db: &SqlitePool,
    name: &str,
    info: &keys::KeyInfo,
    passphrase: Option<String>,
) -> R<SshKey> {
    let id = uuid::Uuid::new_v4().to_string();
    keychain::set_secret(&keychain::key_secret(&id), &info.private_pem).map_err(e)?;
    let has_pass = passphrase.as_deref().map(|p| !p.is_empty()).unwrap_or(false);
    if has_pass {
        keychain::set_secret(&keychain::key_passphrase(&id), passphrase.as_deref().unwrap())
            .map_err(e)?;
    }
    db::insert_key(
        db,
        &id,
        name,
        &info.algorithm,
        &info.public_key,
        &info.fingerprint,
        has_pass,
    )
    .await
    .map_err(e)
}

#[tauri::command]
pub async fn delete_key(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    keychain::delete_secret(&keychain::key_secret(&id)).ok();
    keychain::delete_secret(&keychain::key_passphrase(&id)).ok();
    db::delete_key(&state.db, &id).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

// ----- SSH sessions -----

#[tauri::command]
pub async fn ssh_connect(
    app: AppHandle,
    state: State<'_, AppState>,
    host_id: String,
    cols: u32,
    rows: u32,
    on_data: tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>,
) -> R<String> {
    let host = db::get_host(&state.db, &host_id).await.map_err(e)?;
    let auth = resolve_auth(&host)?;
    let proxy = resolve_proxy(&host)?;
    let jump = resolve_jump(&state.db, &host, 0).await?;
    let addr = host.address.clone();
    let port = host.port as u16;
    let pcmd = host.proxy_command.clone();
    let expected = db::get_known_host(&state.db, &addr, port).await.map_err(e)?.map(|k| k.fingerprint);
    let res = state
        .ssh
        .connect(
            app,
            on_data,
            host.address,
            port,
            host.username,
            auth,
            cols,
            rows,
            host.startup_snippet,
            host.keepalive != 0,
            proxy,
            jump,
            expected,
            true,
            pcmd,
        )
        .await;
    res.map_err(|err| hostkey_error(err, &addr, port))
}

/// Đổi lỗi "HOSTKEY\t..." từ conn.rs sang định dạng cho frontend TOFU, kèm địa chỉ host.
fn hostkey_error(err: anyhow::Error, addr: &str, port: u16) -> String {
    let s = err.to_string();
    if let Some(rest) = s.strip_prefix("HOSTKEY\t") {
        let mut it = rest.splitn(4, '\t');
        let kind = it.next().unwrap_or("unknown");
        let algo = it.next().unwrap_or("");
        let fp = it.next().unwrap_or("");
        let openssh = it.next().unwrap_or("");
        return format!("HOSTKEY|{kind}|{addr}|{port}|{algo}|{fp}|{openssh}");
    }
    s
}

// ----- Known hosts -----

#[tauri::command]
pub async fn known_hosts_list(state: State<'_, AppState>) -> R<Vec<db::KnownHost>> {
    db::list_known_hosts(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn known_hosts_add(
    state: State<'_, AppState>,
    host: String,
    port: u16,
    key_type: String,
    key_b64: String,
    fingerprint: String,
) -> R<()> {
    db::add_known_host(&state.db, &host, port, &key_type, &key_b64, &fingerprint).await.map_err(e)
}

#[tauri::command]
pub async fn known_hosts_delete(state: State<'_, AppState>, id: String) -> R<()> {
    db::delete_known_host(&state.db, &id).await.map_err(e)
}

// ----- SFTP -----

/// Mở SFTP tới server, trả về thư mục home.
#[tauri::command]
pub async fn sftp_open(state: State<'_, AppState>, host_id: String) -> R<String> {
    let host = db::get_host(&state.db, &host_id).await.map_err(e)?;
    let auth = resolve_auth(&host)?;
    let proxy = resolve_proxy(&host)?;
    let jump = resolve_jump(&state.db, &host, 0).await?;
    let port = host.port as u16;
    let expected = db::get_known_host(&state.db, &host.address, port).await.map_err(e)?.map(|k| k.fingerprint);
    state
        .sftp
        .ensure_open(&host.id, &host.address, port, &host.username, auth, proxy, jump, expected, host.proxy_command.clone())
        .await
        .map_err(|err| {
            if err.to_string().starts_with("HOSTKEY\t") {
                format!("Host key for {}:{} doesn't match the saved key — open a terminal to this host to review it.", host.address, port)
            } else {
                err.to_string()
            }
        })
}

// ----- Tunnels (port forwarding) -----

#[tauri::command]
pub async fn get_tunnels(state: State<'_, AppState>) -> R<Vec<Tunnel>> {
    db::list_tunnels(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn upsert_tunnel(app: AppHandle, state: State<'_, AppState>, input: TunnelInput) -> R<Tunnel> {
    let t = db::upsert_tunnel(&state.db, input).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(t)
}

#[tauri::command]
pub async fn delete_tunnel(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    state.tunnels.stop(&id, &app).await;
    db::delete_tunnel(&state.db, &id).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

#[tauri::command]
pub async fn tunnel_active(state: State<'_, AppState>) -> R<Vec<String>> {
    Ok(state.tunnels.active_ids().await)
}

#[tauri::command]
pub async fn tunnel_start(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    let t = db::get_tunnel(&state.db, &id).await.map_err(e)?;
    let host = db::get_host(&state.db, &t.host_id).await.map_err(e)?;
    let auth = resolve_auth(&host)?;
    let proxy = resolve_proxy(&host)?;
    let jump = resolve_jump(&state.db, &host, 0).await?;
    let expected = db::get_known_host(&state.db, &host.address, host.port as u16)
        .await
        .map_err(e)?
        .map(|k| k.fingerprint);
    let spec = TunnelSpec {
        kind: t.kind,
        local_port: t.local_port as u16,
        remote_host: t.remote_host,
        remote_port: t.remote_port.map(|p| p as u16),
        address: host.address,
        port: host.port as u16,
        username: host.username,
        auth,
        proxy,
        jump,
        expected_hostkey: expected,
        proxy_command: host.proxy_command.clone(),
    };
    state.tunnels.start(app, id, spec).await.map_err(e)
}

#[tauri::command]
pub async fn tunnel_stop(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    state.tunnels.stop(&id, &app).await;
    Ok(())
}

// ----- Password manager entries -----

#[tauri::command]
pub async fn get_entries(state: State<'_, AppState>) -> R<Vec<VaultEntry>> {
    db::list_entries(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn upsert_entry(
    app: AppHandle,
    state: State<'_, AppState>,
    input: VaultEntryInput,
) -> R<VaultEntry> {
    let id = input.id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    // Mật khẩu: chỉ ghi khi có nhập (để trống khi sửa = giữ nguyên).
    if let Some(pw) = &input.password {
        if !pw.is_empty() {
            keychain::set_secret(&keychain::entry_password(&id), pw).map_err(e)?;
        }
    }
    // TOTP: Some(non-empty) = đặt; Some("") = xóa; None = giữ nguyên.
    let has_totp = match &input.totp_secret {
        Some(s) if !s.is_empty() => {
            keychain::set_secret(&keychain::entry_totp(&id), s).map_err(e)?;
            true
        }
        Some(_) => {
            keychain::delete_secret(&keychain::entry_totp(&id)).ok();
            false
        }
        None => keychain::get_secret(&keychain::entry_totp(&id)).map_err(e)?.is_some(),
    };

    let entry = db::upsert_entry(&state.db, &input, &id, has_totp).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(entry)
}

#[tauri::command]
pub async fn delete_entry(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    keychain::delete_secret(&keychain::entry_password(&id)).ok();
    keychain::delete_secret(&keychain::entry_totp(&id)).ok();
    vaultfiles::delete_of_entry(&state.db, &vaultfiles::dir(&state.sync_base_path), &id).await.map_err(e)?;
    db::delete_entry(&state.db, &id).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

// ----- File đính kèm của entry (vaultfiles.rs) -----

#[derive(serde::Serialize)]
pub struct EntryFile {
    id: String,
    path: String,
    size: i64,
    local_only: bool,
    /// Nội dung đã có trên máy (false = sẽ tải từ repo đồng bộ khi mở).
    available: bool,
    updated_at: i64,
}

#[tauri::command]
pub async fn entry_files(state: State<'_, AppState>, entry_id: String) -> R<Vec<EntryFile>> {
    let dir = vaultfiles::dir(&state.sync_base_path);
    let rows = db::list_vault_files(&state.db, &entry_id).await.map_err(e)?;
    Ok(rows
        .into_iter()
        .map(|f| EntryFile {
            available: vaultfiles::has_blob(&dir, &f.blob),
            id: f.id,
            path: f.path,
            size: f.size,
            local_only: f.local_only,
            updated_at: f.updated_at,
        })
        .collect())
}

/// Số file của từng entry (biểu tượng kẹp giấy trong danh sách).
#[tauri::command]
pub async fn entry_file_counts(state: State<'_, AppState>) -> R<std::collections::HashMap<String, i64>> {
    db::vault_file_counts(&state.db).await.map_err(e)
}

/// Thêm file / thư mục. Trùng tên mà chưa có `replace` → trả `conflicts`, không đổi gì.
#[tauri::command]
pub async fn entry_files_add(
    app: AppHandle,
    state: State<'_, AppState>,
    entry_id: String,
    paths: Vec<String>,
    local_only: bool,
    replace: bool,
) -> R<vaultfiles::AddResult> {
    let dir = vaultfiles::dir(&state.sync_base_path);
    let r = vaultfiles::add(&state.db, &dir, &entry_id, &paths, local_only, replace).await.map_err(e)?;
    if r.added > 0 {
        schedule_autosync(app, &state);
    }
    Ok(r)
}

#[tauri::command]
pub async fn entry_file_replace(app: AppHandle, state: State<'_, AppState>, id: String, src: String) -> R<()> {
    vaultfiles::replace(&state.db, &vaultfiles::dir(&state.sync_base_path), &id, &src).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

#[tauri::command]
pub async fn entry_file_delete(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    vaultfiles::delete(&state.db, &vaultfiles::dir(&state.sync_base_path), &id).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

#[tauri::command]
pub async fn entry_file_set_local(app: AppHandle, state: State<'_, AppState>, id: String, local_only: bool) -> R<()> {
    // Tải nội dung về trước: sau khi các máy khác bỏ file, đây phải là bản dùng được.
    read_entry_file(&state, &id).await?;
    db::set_vault_file_local(&state.db, &id, local_only).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

/// Nội dung đã giải mã; chưa có trên máy thì tải từ repo đồng bộ.
async fn read_entry_file(state: &AppState, id: &str) -> R<(db::VaultFileRow, Vec<u8>)> {
    let dir = vaultfiles::dir(&state.sync_base_path);
    let f = db::get_vault_file(&state.db, id).await.map_err(e)?;
    let key = vaultfiles::unwrap_key(&f.key, &f.blob).map_err(e)?;
    if let Some(data) = vaultfiles::read_blob(&dir, &f.blob).map_err(e)? {
        let plain = vaultfiles::decrypt_blob(&data, &f.blob, &key).map_err(e)?;
        return Ok((f, plain));
    }
    let missing = |why: String| format!("\"{}\" has not been downloaded to this device yet: {why}", f.path);
    ensure_sync_enabled().map_err(missing)?;
    let (pat, owner, repo) = sync_creds().map_err(missing)?;
    let data = sync::get_file(&pat, &owner, &repo, &f.blob)
        .await
        .map_err(|err| missing(err.to_string()))?
        .ok_or_else(|| missing(format!("it is not in {owner}/{repo}.")))?;
    let plain = vaultfiles::decrypt_blob(&data, &f.blob, &key).map_err(e)?;
    vaultfiles::write_blob(&dir, &f.blob, &data).map_err(e)?;
    Ok((f, plain))
}

/// Nội dung dạng chữ để xem / copy; None = file nhị phân.
#[tauri::command]
pub async fn entry_file_text(state: State<'_, AppState>, id: String) -> R<Option<String>> {
    let (_, data) = read_entry_file(&state, &id).await?;
    Ok(String::from_utf8(data).ok().filter(|s| !s.contains('\0')))
}

#[tauri::command]
pub async fn entry_file_save(state: State<'_, AppState>, id: String, dest: String) -> R<()> {
    let (_, data) = read_entry_file(&state, &id).await?;
    vaultfiles::write_private(std::path::Path::new(&dest), &data).map_err(e)
}

/// Lưu mọi file vào một thư mục mới trong `dir`, giữ cấu trúc. Trả về đường dẫn thư mục đó.
#[tauri::command]
pub async fn entry_files_save_all(state: State<'_, AppState>, entry_id: String, dir: String) -> R<String> {
    let entry = db::get_entry(&state.db, &entry_id).await.map_err(e)?;
    let mut files = Vec::new();
    for f in db::list_vault_files(&state.db, &entry_id).await.map_err(e)? {
        files.push((f.path.clone(), read_entry_file(&state, &f.id).await?.1));
    }
    let root = vaultfiles::export_all(std::path::Path::new(&dir), &entry.title, &files).map_err(e)?;
    Ok(root.to_string_lossy().into_owned())
}

/// Lấy mật khẩu của entry (để copy). Trả về chuỗi rỗng nếu chưa có.
#[tauri::command]
pub async fn entry_password(_state: State<'_, AppState>, id: String) -> R<String> {
    Ok(keychain::get_secret(&keychain::entry_password(&id))
        .map_err(e)?
        .unwrap_or_default())
}

#[derive(serde::Serialize)]
pub struct TotpCode {
    code: String,
    remaining: u64,
}

#[tauri::command]
pub async fn entry_totp_code(_state: State<'_, AppState>, id: String) -> R<TotpCode> {
    let secret = keychain::get_secret(&keychain::entry_totp(&id))
        .map_err(e)?
        .ok_or_else(|| "No TOTP secret for this entry".to_string())?;
    let (code, remaining) = crate::totp::code(&secret).map_err(e)?;
    Ok(TotpCode { code, remaining })
}

#[tauri::command]
pub async fn get_vault_folders(state: State<'_, AppState>) -> R<Vec<String>> {
    db::list_vault_folders(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn create_vault_folder(app: AppHandle, state: State<'_, AppState>, path: String) -> R<()> {
    let path = path.trim().trim_matches('/').to_string();
    if path.is_empty() {
        return Err("Folder name is empty".into());
    }
    db::create_vault_folder(&state.db, &path).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

#[tauri::command]
pub async fn delete_vault_folder(app: AppHandle, state: State<'_, AppState>, path: String) -> R<()> {
    // Xóa mọi entry trong thư mục (và thư mục con) + secret keychain, rồi xóa thư mục.
    let ids = db::entry_ids_in_folder(&state.db, &path).await.map_err(e)?;
    for id in &ids {
        keychain::delete_secret(&keychain::entry_password(id)).ok();
        keychain::delete_secret(&keychain::entry_totp(id)).ok();
        vaultfiles::delete_of_entry(&state.db, &vaultfiles::dir(&state.sync_base_path), id).await.map_err(e)?;
        db::delete_entry(&state.db, id).await.map_err(e)?;
    }
    db::delete_vault_folder(&state.db, &path).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

#[tauri::command]
pub async fn rename_vault_folder(app: AppHandle, state: State<'_, AppState>, old: String, new: String) -> R<()> {
    let new = new.trim().trim_matches('/').to_string();
    if new.is_empty() {
        return Err("Folder name is empty".into());
    }
    db::rename_vault_folder(&state.db, &old, &new).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

// ----- Khóa ứng dụng (mở tool bằng mật khẩu) -----

const APPLOCK: &str = "applock";
const APPLOCK_TIMEOUT: &str = "applock-timeout";
const APPLOCK_TOTP: &str = "applock-totp";
const APPLOCK_REAUTH: &str = "applock-reauth";

#[derive(serde::Serialize)]
pub struct AppLockStatus {
    enabled: bool,
    timeout_mins: u32,
    totp_enabled: bool,
    reauth_mins: u32,
}

#[tauri::command]
pub async fn applock_status() -> R<AppLockStatus> {
    let enabled = keychain::get_secret(APPLOCK).map_err(e)?.is_some();
    let timeout_mins = keychain::get_secret(APPLOCK_TIMEOUT)
        .map_err(e)?
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let totp_enabled = keychain::get_secret(APPLOCK_TOTP).map_err(e)?.is_some();
    let reauth_mins = keychain::get_secret(APPLOCK_REAUTH)
        .map_err(e)?
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Ok(AppLockStatus { enabled, timeout_mins, totp_enabled, reauth_mins })
}

#[derive(serde::Serialize)]
pub struct TotpSetup {
    secret: String,
    uri: String,
    qr_svg: String,
}

/// Tạo secret 2FA mới (chưa bật) + URL + QR để quét.
#[tauri::command]
pub async fn applock_totp_setup() -> R<TotpSetup> {
    let secret = crate::totp::generate_secret_b32();
    let uri = crate::totp::otpauth_url(&secret).map_err(e)?;
    let qr_svg = qrcode::QrCode::new(uri.as_bytes())
        .map(|c| c.render::<qrcode::render::svg::Color>().min_dimensions(180, 180).build())
        .unwrap_or_default();
    Ok(TotpSetup { secret, uri, qr_svg })
}

/// Bật 2FA: xác minh mã người dùng nhập khớp secret rồi mới lưu.
#[tauri::command]
pub async fn applock_totp_enable(secret: String, code: String) -> R<()> {
    if !crate::totp::verify(&secret, &code) {
        return Err("Code doesn't match — check your authenticator app.".into());
    }
    keychain::set_secret(APPLOCK_TOTP, secret.trim()).map_err(e)?;
    Ok(())
}

/// Tắt 2FA (cần đúng mật khẩu app).
#[tauri::command]
pub async fn applock_totp_disable(password: String) -> R<()> {
    match keychain::get_secret(APPLOCK).map_err(e)? {
        Some(phc) if crate::applock::verify(&password, &phc) => {
            keychain::delete_secret(APPLOCK_TOTP).ok();
            Ok(())
        }
        Some(_) => Err("Wrong password".into()),
        None => Ok(()),
    }
}

/// Đặt khoảng thời gian (phút) buộc xác thực lại (kể cả đang hoạt động). 0 = tắt.
#[tauri::command]
pub async fn applock_set_reauth(reauth_mins: u32) -> R<()> {
    keychain::set_secret(APPLOCK_REAUTH, &reauth_mins.to_string()).map_err(e)?;
    Ok(())
}

/// Mở khóa: kiểm tra mật khẩu + (nếu bật) mã 2FA.
#[tauri::command]
pub async fn applock_unlock(password: String, code: Option<String>) -> R<bool> {
    match keychain::get_secret(APPLOCK).map_err(e)? {
        Some(phc) => {
            if !crate::applock::verify(&password, &phc) {
                return Ok(false);
            }
        }
        None => return Ok(true),
    }
    if let Some(secret) = keychain::get_secret(APPLOCK_TOTP).map_err(e)? {
        if !crate::totp::verify(&secret, code.as_deref().unwrap_or("")) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[tauri::command]
pub async fn applock_enable(password: String, timeout_mins: u32) -> R<()> {
    if password.trim().is_empty() {
        return Err("Password is empty".into());
    }
    let phc = crate::applock::hash(&password).map_err(e)?;
    keychain::set_secret(APPLOCK, &phc).map_err(e)?;
    keychain::set_secret(APPLOCK_TIMEOUT, &timeout_mins.to_string()).map_err(e)?;
    Ok(())
}

#[tauri::command]
pub async fn applock_disable(password: String) -> R<()> {
    match keychain::get_secret(APPLOCK).map_err(e)? {
        Some(phc) if crate::applock::verify(&password, &phc) => {
            keychain::delete_secret(APPLOCK).map_err(e)?;
            keychain::delete_secret(APPLOCK_TIMEOUT).ok();
            keychain::delete_secret(APPLOCK_TOTP).ok();
            keychain::delete_secret(APPLOCK_REAUTH).ok();
            Ok(())
        }
        Some(_) => Err("Wrong password".into()),
        None => Ok(()),
    }
}

#[tauri::command]
pub async fn applock_verify(password: String) -> R<bool> {
    match keychain::get_secret(APPLOCK).map_err(e)? {
        Some(phc) => Ok(crate::applock::verify(&password, &phc)),
        None => Ok(true),
    }
}

#[tauri::command]
pub async fn applock_set_timeout(timeout_mins: u32) -> R<()> {
    keychain::set_secret(APPLOCK_TIMEOUT, &timeout_mins.to_string()).map_err(e)?;
    Ok(())
}

// ----- Thông tin app + kiểm tra cập nhật -----

const RELEASES_API: &str = "https://api.github.com/repos/minhngoc2512/termez/releases/latest";
const APT_PACKAGES_URL: &str = "https://minhngoc2512.github.io/termez/apt/Packages";

#[derive(serde::Serialize)]
pub struct UpdateInfo {
    current: String,
    latest: String,
    has_update: bool,
    url: String,
    notes: String,
}

/// App có phải bản cài qua apt/.deb không? (AppImage/rpm/mac/win → false, dùng GitHub.)
fn is_apt_install() -> bool {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("APPIMAGE").is_some() {
            return false; // đang chạy từ AppImage
        }
        std::process::Command::new("dpkg-query")
            .args(["-W", "-f=${Version}", "termez"])
            .output()
            .map(|o| o.status.success() && !o.stdout.is_empty())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Phiên bản termez đang cài trong dpkg (bản cài apt), None nếu không có.
fn dpkg_installed_version() -> Option<String> {
    let out = std::process::Command::new("dpkg-query")
        .args(["-W", "-f=${Version}", "termez"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// Đọc version mới nhất mà apt repo đang phục vụ (parse file `Packages`).
async fn fetch_apt_version() -> anyhow::Result<String> {
    let body = reqwest::Client::new()
        .get(APT_PACKAGES_URL)
        .header("User-Agent", "Termez")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    for line in body.lines() {
        if let Some(v) = line.strip_prefix("Version:") {
            return Ok(v.trim().to_string());
        }
    }
    anyhow::bail!("Không tìm thấy Version trong Packages")
}

/// (html_url, body changelog) của một release theo tag — best-effort cho popup.
async fn release_meta(tag: &str) -> (String, String) {
    let url = format!("https://api.github.com/repos/minhngoc2512/termez/releases/tags/{tag}");
    let fetch = async {
        let j: serde_json::Value = reqwest::Client::new()
            .get(&url)
            .header("User-Agent", "Termez")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok::<_, anyhow::Error>((
            j["html_url"].as_str().unwrap_or("").to_string(),
            j["body"].as_str().unwrap_or("").to_string(),
        ))
    };
    fetch.await.unwrap_or_default()
}

/// Phiên bản hiện tại (lấy từ Cargo.toml lúc biên dịch).
#[tauri::command]
pub fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// So sánh với bản mới nhất. Bản cài apt → so với apt repo (đúng thứ `apt upgrade`
/// lấy được, tránh popup "ma" khi GitHub đã có nhưng repo chưa). Còn lại → GitHub.
#[tauri::command]
pub async fn check_update() -> R<UpdateInfo> {
    let current = env!("CARGO_PKG_VERSION").to_string();

    if is_apt_install() {
        let latest = fetch_apt_version().await.unwrap_or_else(|_| current.clone());
        let has_update = version_gt(&latest, &current);
        let (url, notes) = if has_update {
            release_meta(&format!("v{latest}")).await
        } else {
            (String::new(), String::new())
        };
        return Ok(UpdateInfo { current, latest, has_update, url, notes });
    }

    let resp = reqwest::Client::new()
        .get(RELEASES_API)
        .header("User-Agent", "Termez")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(e)?;
    // Chưa publish release nào — coi như đang ở bản mới nhất.
    if resp.status().as_u16() == 404 {
        return Ok(UpdateInfo {
            latest: current.clone(),
            current,
            has_update: false,
            url: String::new(),
            notes: String::new(),
        });
    }
    if !resp.status().is_success() {
        return Err(format!("GitHub {}", resp.status()));
    }
    let j: serde_json::Value = resp.json().await.map_err(e)?;
    let latest = j["tag_name"].as_str().unwrap_or("").trim_start_matches('v').to_string();
    let url = j["html_url"].as_str().unwrap_or("").to_string();
    let notes = j["body"].as_str().unwrap_or("").to_string();
    let has_update = version_gt(&latest, &current);
    Ok(UpdateInfo { current, latest, has_update, url, notes })
}

/// So sánh semver rút gọn: `a` mới hơn `b`?
fn version_gt(a: &str, b: &str) -> bool {
    // "0.3.0-beta.1" (semver) / "0.3.0~beta.1" (deb): phần sau '-'/'~' là pre-release,
    // THẤP HƠN bản chính thức cùng số (0.3.0-beta.1 < 0.3.0).
    fn split(v: &str) -> (Vec<u64>, Option<&str>) {
        let v = v.trim().trim_start_matches('v');
        let (core, pre) = match v.find(['-', '~']) {
            Some(i) => (&v[..i], Some(&v[i + 1..])),
            None => (v, None),
        };
        (core.split('.').filter_map(|p| p.parse().ok()).collect(), pre)
    }
    // So pre-release theo từng đoạn: số so theo số, chữ so theo chữ (beta.2 < beta.10).
    fn pre_gt(a: &str, b: &str) -> bool {
        let (xa, xb): (Vec<&str>, Vec<&str>) = (a.split('.').collect(), b.split('.').collect());
        for i in 0..xa.len().max(xb.len()) {
            match (xa.get(i), xb.get(i)) {
                (Some(x), Some(y)) if x != y => {
                    return match (x.parse::<u64>(), y.parse::<u64>()) {
                        (Ok(p), Ok(q)) => p > q,
                        _ => x > y,
                    };
                }
                (Some(_), None) => return true,
                (None, Some(_)) => return false,
                _ => {}
            }
        }
        false
    }
    let ((ca, pa), (cb, pb)) = (split(a), split(b));
    for i in 0..ca.len().max(cb.len()) {
        let x = ca.get(i).copied().unwrap_or(0);
        let y = cb.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    match (pa, pb) {
        (None, Some(_)) => true, // bản chính thức > pre-release
        (Some(x), Some(y)) => pre_gt(x, y),
        _ => false,
    }
}

#[cfg(test)]
mod version_tests {
    use super::version_gt;

    #[test]
    fn release_ordering() {
        assert!(version_gt("0.3.0", "0.2.21"));
        assert!(version_gt("0.2.21", "0.2.9"));
        assert!(!version_gt("0.2.21", "0.2.21"));
        assert!(!version_gt("0.2.9", "0.2.21"));
        assert!(version_gt("v0.3.0", "0.2.21"));
    }

    #[test]
    fn prerelease_ordering() {
        assert!(version_gt("0.3.0", "0.3.0-beta.1")); // lên bản chính thức từ beta
        assert!(!version_gt("0.3.0-beta.1", "0.3.0"));
        assert!(version_gt("0.3.0-beta.1", "0.2.21"));
        assert!(version_gt("0.3.0-beta.2", "0.3.0-beta.1"));
        assert!(version_gt("0.3.0-beta.10", "0.3.0-beta.2"));
        assert!(version_gt("0.3.0-rc.1", "0.3.0-beta.9"));
        assert!(version_gt("0.3.0", "0.3.0~beta.1")); // version kiểu deb (apt repo)
        assert!(!version_gt("0.3.0-beta.1", "0.3.0-beta.1"));
    }
}

/// Cập nhật gói `termez` qua apt. Dùng `pkexec` để polkit hỏi mật khẩu (app
/// KHÔNG chạm vào mật khẩu). Chỉ hợp lệ khi cài qua apt/.deb.
#[tauri::command]
pub async fn update_apply() -> R<String> {
    let before = dpkg_installed_version();
    let out = tokio::process::Command::new("pkexec")
        .arg("sh")
        .arg("-c")
        .arg("apt-get update -qq && apt-get install -y --only-upgrade termez")
        .output()
        .await
        .map_err(|err| format!("Không chạy được pkexec/apt: {err}"))?;
    if out.status.success() {
        // apt chạy OK nhưng version không đổi → repo chưa có bản mới (no-op).
        // Báo rõ để UI không lặng lẽ khởi động lại làm người dùng tưởng lỗi.
        let after = dpkg_installed_version();
        if before.is_some() && before == after {
            return Err(format!(
                "NOUPDATE|apt repo chưa có bản mới (đang ở {}). Bản mới có thể chưa được đẩy lên repo — thử lại sau ít phút.",
                before.unwrap_or_default()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let code = out.status.code().unwrap_or(-1);
        // pkexec: 126 = user hủy/không có quyền, 127 = lỗi xác thực.
        let stderr = String::from_utf8_lossy(&out.stderr);
        if code == 126 || code == 127 {
            Err("Đã hủy hoặc xác thực thất bại.".into())
        } else {
            Err(format!("apt lỗi ({code}): {}", stderr.trim()))
        }
    }
}

/// Lấy changelog (body) của một release theo tag — dùng cho popup sau khi update.
#[tauri::command]
pub async fn release_notes(tag: String) -> R<String> {
    let url = format!("https://api.github.com/repos/minhngoc2512/termez/releases/tags/{tag}");
    let resp = reqwest::Client::new()
        .get(&url)
        .header("User-Agent", "Termez")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(e)?;
    if !resp.status().is_success() {
        return Ok(String::new());
    }
    let j: serde_json::Value = resp.json().await.map_err(e)?;
    Ok(j["body"].as_str().unwrap_or("").to_string())
}

/// Khởi động lại app (sau khi cập nhật xong).
#[tauri::command]
pub fn app_relaunch(app: AppHandle) {
    app.restart();
}

// ----- Quét mạng (TCP connect) -----

#[tauri::command]
pub async fn scan_hosts(
    cidr: String,
    port: u16,
    timeout_ms: Option<u64>,
    concurrency: Option<usize>,
) -> R<Vec<String>> {
    crate::scan::scan_hosts(&cidr, port, timeout_ms.unwrap_or(400), concurrency.unwrap_or(256))
        .await
        .map_err(e)
}

#[tauri::command]
pub async fn scan_ports(
    target: String,
    ports: Vec<u16>,
    timeout_ms: Option<u64>,
    concurrency: Option<usize>,
) -> R<Vec<u16>> {
    crate::scan::scan_ports(&target, ports, timeout_ms.unwrap_or(500), concurrency.unwrap_or(256))
        .await
        .map_err(e)
}

#[tauri::command]
pub async fn scan_lan(
    cidr: String,
    timeout_ms: Option<u64>,
    concurrency: Option<usize>,
) -> R<Vec<crate::scan::LanDevice>> {
    crate::scan::scan_lan(&cidr, timeout_ms.unwrap_or(500), concurrency.unwrap_or(256))
        .await
        .map_err(e)
}

#[tauri::command]
pub async fn local_cidr() -> R<Option<String>> {
    Ok(crate::scan::local_cidr())
}

// ----- Cloudflare DNS -----

const CF_TOKEN: &str = "cf-token";
const CF_URL: &str = "cf-url";
const CF_ACCOUNT: &str = "cf-account";

#[derive(serde::Serialize)]
pub struct CfConfig {
    api_url: String,
    account_id: String,
    has_token: bool,
}

fn cf_client() -> R<crate::cloudflare::CfClient> {
    let token = keychain::get_secret(CF_TOKEN)
        .map_err(e)?
        .ok_or_else(|| "Cloudflare API token is not set".to_string())?;
    let url = keychain::get_secret(CF_URL)
        .map_err(e)?
        .unwrap_or_else(|| crate::cloudflare::DEFAULT_BASE.to_string());
    Ok(crate::cloudflare::CfClient::new(url, token))
}

#[tauri::command]
pub async fn cf_get_config() -> R<CfConfig> {
    Ok(CfConfig {
        api_url: keychain::get_secret(CF_URL)
            .map_err(e)?
            .unwrap_or_else(|| crate::cloudflare::DEFAULT_BASE.to_string()),
        account_id: keychain::get_secret(CF_ACCOUNT).map_err(e)?.unwrap_or_default(),
        has_token: keychain::get_secret(CF_TOKEN).map_err(e)?.is_some(),
    })
}

#[tauri::command]
pub async fn cf_save_config(api_url: String, account_id: String, token: Option<String>) -> R<()> {
    let url = if api_url.trim().is_empty() {
        crate::cloudflare::DEFAULT_BASE.to_string()
    } else {
        api_url.trim().to_string()
    };
    keychain::set_secret(CF_URL, &url).map_err(e)?;
    keychain::set_secret(CF_ACCOUNT, account_id.trim()).map_err(e)?;
    if let Some(t) = token {
        if !t.trim().is_empty() {
            keychain::set_secret(CF_TOKEN, t.trim()).map_err(e)?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn cf_clear_config() -> R<()> {
    keychain::delete_secret(CF_TOKEN).ok();
    keychain::delete_secret(CF_URL).ok();
    keychain::delete_secret(CF_ACCOUNT).ok();
    Ok(())
}

#[tauri::command]
pub async fn cf_verify() -> R<()> {
    cf_client()?.verify().await.map_err(e)
}

#[tauri::command]
pub async fn cf_list_zones() -> R<Vec<crate::cloudflare::Zone>> {
    let account = keychain::get_secret(CF_ACCOUNT).map_err(e)?;
    cf_client()?.list_zones(account.as_deref()).await.map_err(e)
}

#[tauri::command]
pub async fn cf_list_records(zone_id: String) -> R<Vec<crate::cloudflare::DnsRecord>> {
    cf_client()?.list_records(&zone_id).await.map_err(e)
}

#[tauri::command]
pub async fn cf_create_record(
    zone_id: String,
    input: crate::cloudflare::DnsInput,
) -> R<crate::cloudflare::DnsRecord> {
    cf_client()?.create_record(&zone_id, &input).await.map_err(e)
}

#[tauri::command]
pub async fn cf_update_record(
    zone_id: String,
    id: String,
    input: crate::cloudflare::DnsInput,
) -> R<crate::cloudflare::DnsRecord> {
    cf_client()?.update_record(&zone_id, &id, &input).await.map_err(e)
}

#[tauri::command]
pub async fn cf_delete_record(zone_id: String, id: String) -> R<()> {
    cf_client()?.delete_record(&zone_id, &id).await.map_err(e)
}

// ----- Lưu trữ S3/R2/MinIO -----

async fn s3_for(db: &SqlitePool, bucket_id: &str) -> R<crate::s3::S3> {
    let b = db::get_bucket(db, bucket_id).await.map_err(e)?;
    let secret = keychain::get_secret(&keychain::storage_secret(bucket_id))
        .map_err(e)?
        .ok_or_else(|| "Secret key is not set for this connection".to_string())?;
    Ok(crate::s3::S3::new(
        b.endpoint,
        b.region.unwrap_or_default(),
        b.access_key,
        secret,
        b.bucket,
    ))
}

#[tauri::command]
pub async fn get_buckets(state: State<'_, AppState>) -> R<Vec<db::StorageBucket>> {
    db::list_buckets(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn upsert_bucket(
    state: State<'_, AppState>,
    input: db::StorageBucketInput,
) -> R<db::StorageBucket> {
    let id = input.id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let bucket = db::upsert_bucket(&state.db, &input, &id).await.map_err(e)?;
    if let Some(secret) = &input.secret_key {
        if !secret.trim().is_empty() {
            keychain::set_secret(&keychain::storage_secret(&id), secret).map_err(e)?;
        }
    }
    Ok(bucket)
}

#[tauri::command]
pub async fn delete_bucket(state: State<'_, AppState>, id: String) -> R<()> {
    db::delete_bucket(&state.db, &id).await.map_err(e)?;
    keychain::delete_secret(&keychain::storage_secret(&id)).ok();
    Ok(())
}

#[tauri::command]
pub async fn s3_list(
    state: State<'_, AppState>,
    bucket_id: String,
    prefix: String,
    token: Option<String>,
) -> R<crate::s3::Listing> {
    s3_for(&state.db, &bucket_id).await?.list(&prefix, token.as_deref()).await.map_err(e)
}

#[tauri::command]
pub async fn s3_upload(
    state: State<'_, AppState>,
    bucket_id: String,
    key: String,
    file_path: String,
) -> R<()> {
    s3_for(&state.db, &bucket_id).await?.put_file(&key, &file_path).await.map_err(e)
}

#[tauri::command]
pub async fn s3_delete(state: State<'_, AppState>, bucket_id: String, key: String) -> R<()> {
    s3_for(&state.db, &bucket_id).await?.delete(&key).await.map_err(e)
}

#[tauri::command]
pub async fn s3_presign(
    state: State<'_, AppState>,
    bucket_id: String,
    key: String,
    expires: u64,
) -> R<String> {
    let s3 = s3_for(&state.db, &bucket_id).await?;
    Ok(s3.presign_get(&key, expires))
}

/// Copy/move một object. `move_it = true` → xóa nguồn sau khi copy.
#[tauri::command]
pub async fn s3_copy(
    state: State<'_, AppState>,
    bucket_id: String,
    src_key: String,
    dst_key: String,
    move_it: bool,
) -> R<()> {
    if src_key == dst_key {
        return Ok(());
    }
    let s3 = s3_for(&state.db, &bucket_id).await?;
    s3.copy(&src_key, &dst_key).await.map_err(e)?;
    if move_it {
        s3.delete(&src_key).await.map_err(e)?;
    }
    Ok(())
}

/// Duyệt các path cục bộ → danh sách (local, key trên bucket, size). Thư mục đi đệ quy.
fn plan_uploads(paths: &[String], prefix: &str) -> Vec<(String, String, u64)> {
    let mut out = Vec::new();
    for p in paths {
        let path = std::path::Path::new(p);
        let Ok(meta) = std::fs::metadata(path) else { continue };
        if meta.is_file() {
            if let Some(name) = path.file_name() {
                out.push((p.clone(), format!("{prefix}{}", name.to_string_lossy()), meta.len()));
            }
        } else if meta.is_dir() {
            let base = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            for entry in walkdir::WalkDir::new(path).into_iter().flatten() {
                if entry.file_type().is_file() {
                    let rel = entry.path().strip_prefix(path).unwrap_or(entry.path())
                        .to_string_lossy().replace('\\', "/");
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    out.push((entry.path().to_string_lossy().to_string(), format!("{prefix}{base}/{rel}"), size));
                }
            }
        }
    }
    out
}

#[derive(serde::Serialize)]
pub struct UploadPlan {
    count: usize,
    total: u64,
    conflicts: Vec<String>,
}

#[tauri::command]
pub async fn s3_upload_plan(
    state: State<'_, AppState>,
    bucket_id: String,
    prefix: String,
    paths: Vec<String>,
) -> R<UploadPlan> {
    let p = prefix.clone();
    let planned = tokio::task::spawn_blocking(move || plan_uploads(&paths, &p)).await.map_err(e)?;
    let total = planned.iter().map(|x| x.2).sum();
    let s3 = s3_for(&state.db, &bucket_id).await?;
    let existing: std::collections::HashSet<String> =
        s3.list_all_keys(&prefix).await.map_err(e)?.into_iter().collect();
    let conflicts: Vec<String> = planned
        .iter()
        .filter(|x| existing.contains(&x.1))
        .map(|x| x.1.clone())
        .take(200)
        .collect();
    Ok(UploadPlan { count: planned.len(), total, conflicts })
}

/// Upload nhiều file/thư mục, phát event "s3:progress". mode: overwrite | skip | replace.
#[tauri::command]
pub async fn s3_upload_run(
    app: AppHandle,
    state: State<'_, AppState>,
    bucket_id: String,
    prefix: String,
    paths: Vec<String>,
    mode: String,
) -> R<u32> {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    let p = prefix.clone();
    let paths2 = paths.clone();
    let planned = tokio::task::spawn_blocking(move || plan_uploads(&paths2, &p)).await.map_err(e)?;
    let s3 = s3_for(&state.db, &bucket_id).await?;

    let existing: std::collections::HashSet<String> = if mode == "skip" {
        s3.list_all_keys(&prefix).await.map_err(e)?.into_iter().collect()
    } else {
        std::collections::HashSet::new()
    };

    if mode == "replace" {
        for pth in &paths {
            let path = std::path::Path::new(pth);
            if path.is_dir() {
                if let Some(name) = path.file_name() {
                    let pfx = format!("{prefix}{}/", name.to_string_lossy());
                    for k in s3.list_all_keys(&pfx).await.map_err(e)? {
                        s3.delete(&k).await.ok();
                    }
                }
            }
        }
    }

    let total: u64 = planned.iter().map(|x| x.2).sum();
    let done = Arc::new(AtomicU64::new(0));
    let fin = Arc::new(AtomicBool::new(false));
    let cur = Arc::new(Mutex::new(String::new()));

    {
        let (app, done, fin, cur) = (app.clone(), done.clone(), fin.clone(), cur.clone());
        tokio::spawn(async move {
            let mut last = 0u64;
            let mut last_t = std::time::Instant::now();
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if fin.load(Ordering::Relaxed) {
                    break;
                }
                let d = done.load(Ordering::Relaxed);
                let now = std::time::Instant::now();
                let dt = now.duration_since(last_t).as_secs_f64().max(1e-3);
                let speed = d.saturating_sub(last) as f64 / dt;
                let file = cur.lock().unwrap().clone();
                let _ = app.emit(
                    "s3:progress",
                    serde_json::json!({"done":d,"total":total,"speed":speed,"file":file,"fin":false}),
                );
                last = d;
                last_t = now;
            }
        });
    }

    let mut count = 0u32;
    for (local, key, size) in planned {
        if mode == "skip" && existing.contains(&key) {
            done.fetch_add(size, Ordering::Relaxed);
            continue;
        }
        *cur.lock().unwrap() = key.clone();
        if let Err(err) = s3.put_counting(&key, &local, done.clone()).await {
            fin.store(true, Ordering::Relaxed);
            return Err(e(err));
        }
        count += 1;
    }
    fin.store(true, Ordering::Relaxed);
    let _ = app.emit("s3:progress", serde_json::json!({"done":total,"total":total,"speed":0.0,"file":"","fin":true}));
    Ok(count)
}

#[tauri::command]
pub async fn s3_create_folder(state: State<'_, AppState>, bucket_id: String, key: String) -> R<()> {
    let key = if key.ends_with('/') { key } else { format!("{key}/") };
    s3_for(&state.db, &bucket_id).await?.put_empty(&key).await.map_err(e)
}

#[tauri::command]
pub async fn s3_download(
    state: State<'_, AppState>,
    bucket_id: String,
    key: String,
    dest_path: String,
) -> R<()> {
    s3_for(&state.db, &bucket_id).await?.get_to_file(&key, &dest_path).await.map_err(e)
}

/// Xóa cả "thư mục": mọi object dưới `prefix`.
#[tauri::command]
pub async fn s3_delete_prefix(
    state: State<'_, AppState>,
    bucket_id: String,
    prefix: String,
) -> R<u32> {
    let s3 = s3_for(&state.db, &bucket_id).await?;
    let keys = s3.list_all_keys(&prefix).await.map_err(e)?;
    let mut count = 0;
    for k in keys {
        s3.delete(&k).await.map_err(e)?;
        count += 1;
    }
    Ok(count)
}

/// Copy/move cả "thư mục" (mọi object dưới `src_prefix`) sang `dst_prefix`.
#[tauri::command]
pub async fn s3_copy_prefix(
    state: State<'_, AppState>,
    bucket_id: String,
    src_prefix: String,
    dst_prefix: String,
    move_it: bool,
) -> R<u32> {
    if src_prefix == dst_prefix || dst_prefix.starts_with(&src_prefix) {
        return Err("Cannot copy a folder into itself".into());
    }
    let s3 = s3_for(&state.db, &bucket_id).await?;
    let keys = s3.list_all_keys(&src_prefix).await.map_err(e)?;
    let mut count = 0;
    for k in keys {
        let dst = format!("{}{}", dst_prefix, &k[src_prefix.len()..]);
        s3.copy(&k, &dst).await.map_err(e)?;
        if move_it {
            s3.delete(&k).await.map_err(e)?;
        }
        count += 1;
    }
    Ok(count)
}

/// Chuyển 1 object giữa 2 bucket qua file tạm (tải nguồn → đẩy đích). Chạy được mọi cặp provider.
async fn transfer_one(
    src: &crate::s3::S3,
    dst: &crate::s3::S3,
    src_key: &str,
    dst_key: &str,
) -> anyhow::Result<()> {
    let tmp = std::env::temp_dir().join(format!("termez-xfer-{}", uuid::Uuid::new_v4()));
    let tmp_s = tmp.to_string_lossy().to_string();
    let res = async {
        src.get_to_file(src_key, &tmp_s).await?;
        dst.put_file(dst_key, &tmp_s).await
    }
    .await;
    let _ = std::fs::remove_file(&tmp);
    res
}

#[tauri::command]
pub async fn s3_transfer(
    state: State<'_, AppState>,
    src_bucket_id: String,
    src_key: String,
    dst_bucket_id: String,
    dst_key: String,
) -> R<()> {
    let src = s3_for(&state.db, &src_bucket_id).await?;
    let dst = s3_for(&state.db, &dst_bucket_id).await?;
    transfer_one(&src, &dst, &src_key, &dst_key).await.map_err(e)
}

/// Chuyển cả "thư mục" giữa 2 bucket. Phát event "s3:xfer" tiến trình theo từng file.
#[tauri::command]
pub async fn s3_transfer_prefix(
    app: AppHandle,
    state: State<'_, AppState>,
    src_bucket_id: String,
    src_prefix: String,
    dst_bucket_id: String,
    dst_prefix: String,
) -> R<u32> {
    let src = s3_for(&state.db, &src_bucket_id).await?;
    let dst = s3_for(&state.db, &dst_bucket_id).await?;
    let keys = src.list_all_keys(&src_prefix).await.map_err(e)?;
    let total = keys.len();
    let mut count = 0u32;
    for k in keys {
        let dst_key = format!("{}{}", dst_prefix, &k[src_prefix.len()..]);
        transfer_one(&src, &dst, &k, &dst_key).await.map_err(e)?;
        count += 1;
        let _ = app.emit(
            "s3:xfer",
            serde_json::json!({ "done": count, "total": total, "file": k, "fin": false }),
        );
    }
    let _ = app.emit("s3:xfer", serde_json::json!({ "done": total, "total": total, "file": "", "fin": true }));
    Ok(count)
}

#[derive(serde::Deserialize)]
struct ImportedEntry {
    title: String,
    username: Option<String>,
    password: Option<String>,
    url: Option<String>,
    notes: Option<String>,
    totp: Option<String>,
    #[serde(default)]
    group: Option<String>,
}

#[derive(serde::Deserialize)]
struct SidecarOutput {
    ok: bool,
    #[serde(default)]
    entries: Vec<ImportedEntry>,
    #[serde(default)]
    error: Option<String>,
}

/// Tìm binary sidecar `kdbx-import`: cạnh app (bản đóng gói/dev do Tauri copy),
/// hoặc trong thư mục `binaries/` của src-tauri (khi chạy dev từ mã nguồn).
fn kdbx_sidecar_path() -> Option<std::path::PathBuf> {
    let matches = |name: &std::ffi::OsStr| {
        let s = name.to_string_lossy();
        s == "kdbx-import" || s.starts_with("kdbx-import-") || s.starts_with("kdbx-import.")
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if let Ok(rd) = std::fs::read_dir(dir) {
                for ent in rd.flatten() {
                    if matches(&ent.file_name()) {
                        return Some(ent.path());
                    }
                }
            }
        }
    }
    let mut dev = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    dev.push("binaries");
    if let Ok(rd) = std::fs::read_dir(&dev) {
        for ent in rd.flatten() {
            if matches(&ent.file_name()) {
                return Some(ent.path());
            }
        }
    }
    None
}

/// Import các entry từ file KeePass (.kdbx) vào vault, qua sidecar tách biệt.
#[tauri::command]
pub async fn import_kdbx(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    password: String,
) -> R<String> {
    let bin = kdbx_sidecar_path()
        .ok_or_else(|| "Không tìm thấy trình import KeePass (kdbx-import).".to_string())?;

    let imported = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<ImportedEntry>> {
        use std::io::Write;
        let mut child = std::process::Command::new(&bin)
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        // Ghi mật khẩu vào stdin rồi đóng (EOF) để sidecar đọc xong.
        child
            .stdin
            .take()
            .expect("stdin piped")
            .write_all(password.as_bytes())?;
        let output = child.wait_with_output()?;
        let parsed: SidecarOutput = serde_json::from_slice(&output.stdout)
            .map_err(|e| anyhow::anyhow!("Kết quả sidecar không hợp lệ: {e}"))?;
        if !parsed.ok {
            anyhow::bail!(parsed.error.unwrap_or_else(|| "Import thất bại.".into()));
        }
        Ok(parsed.entries)
    })
    .await
    .map_err(e)?
    .map_err(e)?;

    let mut count = 0;
    let mut folders: std::collections::HashSet<String> = std::collections::HashSet::new();
    for it in imported {
        let id = uuid::Uuid::new_v4().to_string();
        if let Some(pw) = &it.password {
            if !pw.is_empty() {
                keychain::set_secret(&keychain::entry_password(&id), pw).map_err(e)?;
            }
        }
        let has_totp = if let Some(t) = &it.totp {
            keychain::set_secret(&keychain::entry_totp(&id), t).map_err(e)?;
            true
        } else {
            false
        };
        // Giữ nguyên cấu trúc thư mục KeePass dưới "Imported/".
        let folder = match it.group.as_deref() {
            Some(g) if !g.is_empty() => format!("Imported/{g}"),
            _ => "Imported".to_string(),
        };
        // Ghi lại mọi cấp thư mục để cây folder đầy đủ (kể cả nhóm rỗng-ish).
        let mut acc = String::new();
        for seg in folder.split('/') {
            acc = if acc.is_empty() { seg.to_string() } else { format!("{acc}/{seg}") };
            folders.insert(acc.clone());
        }
        let input = VaultEntryInput {
            id: Some(id.clone()),
            title: it.title,
            username: it.username,
            url: it.url,
            notes: it.notes,
            tags: None,
            folder: Some(folder),
            linked_host_id: None,
            password: None,
            totp_secret: None,
        };
        db::upsert_entry(&state.db, &input, &id, has_totp).await.map_err(e)?;
        count += 1;
    }
    for f in &folders {
        db::create_vault_folder(&state.db, f).await.ok();
    }
    schedule_autosync(app, &state);
    Ok(format!("Imported {count} entries from KeePass"))
}

// ----- Cloud sync (GitHub) -----
//
// An toàn dữ liệu (sau sự cố 10-01, khi một instance test đẩy vault gần rỗng đè
// lên vault thật vì dùng chung keychain):
//  - Mốc đồng bộ (sha lần sync trước) lưu theo TỪNG thư mục dữ liệu
//    (`sync-state.json` cạnh `sync-base.enc`), không dùng chung trong keychain.
//  - `sync::mass_loss` chặn mọi lần đẩy/kéo làm mất hàng loạt dữ liệu: auto-sync
//    tạm dừng và hỏi người dùng (sự kiện `sync:guard`).
//  - Trước khi áp dữ liệu từ cloud xuống máy: tự sao lưu bản trên máy vào `backups/`.
//  - `TERMEZ_NO_SYNC=1` tắt hẳn sync cho instance đó (dev/test).

const SYNC_PAT: &str = "sync:pat";
const SYNC_REPO: &str = "sync:repo";
const SYNC_MASTER: &str = "sync:master";
const SYNC_AUTO: &str = "sync:auto";
/// Mốc đồng bộ kiểu cũ (dùng chung trong keychain) — chỉ đọc một lần để chuyển sang file.
const SYNC_SHA_LEGACY: &str = "sync:sha";
/// Tiền tố lỗi khi bị chặn vì mất dữ liệu hàng loạt: "SYNC_GUARD|push|…" / "SYNC_GUARD|pull|…".
const GUARD: &str = "SYNC_GUARD|";

fn sync_disabled() -> bool {
    std::env::var("TERMEZ_NO_SYNC").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn ensure_sync_enabled() -> R<()> {
    if sync_disabled() {
        return Err("Cloud sync is disabled for this instance (TERMEZ_NO_SYNC=1).".into());
    }
    Ok(())
}

#[derive(serde::Serialize)]
pub struct SyncConfig {
    repo: Option<String>,
    has_pat: bool,
    auto: bool,
    /// Instance chạy với TERMEZ_NO_SYNC=1.
    disabled: bool,
    /// Auto-sync đang tạm dừng vì bị chặn (mất dữ liệu hàng loạt).
    paused: bool,
}

#[tauri::command]
pub async fn sync_get_config(state: State<'_, AppState>) -> R<SyncConfig> {
    let repo = keychain::get_secret(SYNC_REPO).map_err(e)?;
    let has_pat = keychain::get_secret(SYNC_PAT).map_err(e)?.is_some();
    let auto = keychain::get_secret(SYNC_AUTO).map_err(e)?.as_deref() == Some("1");
    Ok(SyncConfig {
        repo,
        has_pat,
        auto,
        disabled: sync_disabled(),
        paused: state.sync_paused.load(std::sync::atomic::Ordering::Relaxed),
    })
}

/// Bật/tắt auto-sync. Khi bật, lưu master password vào keychain để tự mã hóa khi backup.
#[tauri::command]
pub async fn sync_set_auto(
    _state: State<'_, AppState>,
    enabled: bool,
    master: Option<String>,
) -> R<()> {
    ensure_sync_enabled()?;
    if enabled {
        let m = master.filter(|m| !m.is_empty());
        if let Some(m) = m {
            keychain::set_secret(SYNC_MASTER, &m).map_err(e)?;
        } else if keychain::get_secret(SYNC_MASTER).map_err(e)?.is_none() {
            return Err("Enter your master password to enable auto-sync".into());
        }
        keychain::set_secret(SYNC_AUTO, "1").map_err(e)?;
    } else {
        keychain::delete_secret(SYNC_AUTO).ok();
        keychain::delete_secret(SYNC_MASTER).ok();
    }
    Ok(())
}

// ---- Mốc đồng bộ theo thư mục dữ liệu ----

fn sync_state_path(base_path: &std::path::Path) -> std::path::PathBuf {
    base_path.with_file_name("sync-state.json")
}

/// Sha của vault.enc ở lần đồng bộ trước của THƯ MỤC DỮ LIỆU NÀY. Lỗi đọc → lỗi
/// (không coi là "chưa có", để không lỡ tay merge sai).
fn get_last_sha(base_path: &std::path::Path) -> anyhow::Result<Option<String>> {
    let p = sync_state_path(base_path);
    match std::fs::read_to_string(&p) {
        Ok(s) => {
            let v: serde_json::Value = serde_json::from_str(&s)?;
            Ok(v["last_sha"].as_str().filter(|s| !s.is_empty()).map(str::to_string))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Nâng cấp từ bản lưu mốc trong keychain: chỉ tin khi thư mục này đã có
            // base (tức chính nó từng đồng bộ) — instance mới / thư mục test thì không.
            if base_path.exists() {
                if let Some(sha) = keychain::get_secret(SYNC_SHA_LEGACY)?.filter(|s| !s.is_empty()) {
                    set_last_sha(base_path, &sha)?;
                    return Ok(Some(sha));
                }
            }
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

fn set_last_sha(base_path: &std::path::Path, sha: &str) -> anyhow::Result<()> {
    let p = sync_state_path(base_path);
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::json!({ "last_sha": sha }).to_string())?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

enum PushOutcome {
    Pushed(String),
}
enum PullOutcome {
    UpToDate,
    Pulled,
}

/// Gom toàn bộ dữ liệu + secret từ DB/keychain thành Vault (chưa mã hóa).
async fn build_vault(db: &SqlitePool) -> anyhow::Result<sync::Vault> {
    let hosts = db::list_hosts(db).await?;
    let groups = db::list_groups(db).await?;
    let keys = db::list_keys(db).await?;
    let tunnels = db::list_tunnels(db).await?;
    let entries = db::list_entries(db).await?;
    let folders = db::list_vault_folders(db).await?;
    let buckets = db::list_buckets(db).await?;

    let mut secrets = std::collections::HashMap::new();
    for b in &buckets {
        let acc = keychain::storage_secret(&b.id);
        if let Some(v) = keychain::get_secret(&acc)? {
            secrets.insert(acc, v);
        }
    }
    for h in &hosts {
        for acc in [keychain::host_password(&h.id), keychain::proxy_password(&h.id)] {
            if let Some(v) = keychain::get_secret(&acc)? {
                secrets.insert(acc, v);
            }
        }
    }
    for k in &keys {
        for acc in [keychain::key_secret(&k.id), keychain::key_passphrase(&k.id)] {
            if let Some(v) = keychain::get_secret(&acc)? {
                secrets.insert(acc, v);
            }
        }
    }
    for en in &entries {
        for acc in [keychain::entry_password(&en.id), keychain::entry_totp(&en.id)] {
            if let Some(v) = keychain::get_secret(&acc)? {
                secrets.insert(acc, v);
            }
        }
    }

    let db_connections = db::list_db_connections(db).await?;
    let db_groups = db::list_db_groups(db).await?;
    let mut db_secrets = std::collections::HashMap::new();
    for c in &db_connections {
        let acc = keychain::db_password(&c.id);
        if let Some(v) = keychain::get_secret(&acc)? {
            db_secrets.insert(acc, v);
        }
    }

    Ok(sync::Vault {
        version: 1,
        hosts,
        groups,
        keys,
        tunnels,
        entries,
        folders,
        buckets,
        secrets,
        db_connections: Some(db_connections),
        db_groups: Some(db_groups),
        db_secrets: Some(db_secrets),
        files: vaultfiles::to_sync(db).await?,
    })
}

/// Đẩy nội dung các file chưa có trên repo. Luôn gọi TRƯỚC khi đẩy vault: vault trên cloud
/// không được nhắc tới file chưa có nội dung. Từng file xong là ghi nhận ngay, bị ngắt giữa
/// chừng thì lần sau làm tiếp.
async fn upload_files(
    db: &SqlitePool,
    base_path: &std::path::Path,
    (pat, owner, repo): (&str, &str, &str),
    vault: &sync::Vault,
    remote: Option<&sync::Vault>,
) -> anyhow::Result<()> {
    let Some(files) = vault.files.as_ref().filter(|f| !f.is_empty()) else { return Ok(()) };
    let target = format!("{owner}/{repo}");
    let dir = vaultfiles::dir(base_path);
    let mut done: std::collections::HashSet<String> =
        remote.iter().flat_map(|v| v.files.iter().flatten()).map(|f| f.blob.clone()).collect();
    done.extend(
        db::list_synced_vault_files(db)
            .await?
            .into_iter()
            .filter(|f| f.uploaded_to.as_deref() == Some(&target))
            .map(|f| f.blob),
    );
    for f in files.iter().filter(|f| !done.contains(&f.blob)) {
        // Không có trên máy này (chưa kịp tải về) → máy đã thêm nó là bên đẩy lên.
        let Some(data) = vaultfiles::read_blob(&dir, &f.blob)? else { continue };
        sync::put_file(pat, owner, repo, &f.blob, &data).await?;
        db::set_vault_file_uploaded(db, &f.blob, &target).await?;
    }
    Ok(())
}

/// Tải sẵn các file mới từ máy khác để dùng được khi không có mạng. Lỗi thì thôi: mở file sẽ
/// tải lại.
async fn fetch_missing_files(db: &SqlitePool, base_path: &std::path::Path, pat: &str, owner: &str, repo: &str) -> anyhow::Result<()> {
    let dir = vaultfiles::dir(base_path);
    for f in db::list_synced_vault_files(db).await? {
        if vaultfiles::has_blob(&dir, &f.blob) {
            continue;
        }
        if let Some(data) = sync::get_file(pat, owner, repo, &f.blob).await? {
            vaultfiles::decrypt_blob(&data, &f.blob, &vaultfiles::unwrap_key(&f.key, &f.blob)?)?;
            vaultfiles::write_blob(&dir, &f.blob, &data)?;
            db::set_vault_file_uploaded(db, &f.blob, &format!("{owner}/{repo}")).await?;
        }
    }
    Ok(())
}
fn spawn_fetch_files(db: &SqlitePool, base_path: &std::path::Path, pat: &str, owner: &str, repo: &str) {
    let (db, base) = (db.clone(), base_path.to_path_buf());
    let (pat, owner, repo) = (pat.to_string(), owner.to_string(), repo.to_string());
    tokio::spawn(async move {
        let _ = fetch_missing_files(&db, &base, &pat, &owner, &repo).await;
    });
}

fn encode_vault(vault: &sync::Vault, master: &str) -> anyhow::Result<String> {
    let json = serde_json::to_vec(vault)?;
    let enc = sync::encrypt(&json, master)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&enc))
}
fn decode_vault(content_b64: &str, master: &str) -> anyhow::Result<sync::Vault> {
    let enc = base64::engine::general_purpose::STANDARD.decode(content_b64.as_bytes())?;
    let json = sync::decrypt(&enc, master)?;
    Ok(serde_json::from_slice(&json)?)
}
fn vault_summary(v: &sync::Vault) -> String {
    let dbs = v.db_connections.as_ref().map_or(0, Vec::len);
    if dbs > 0 {
        format!("Synced {} hosts, {} keys, {} tunnels, {dbs} databases", v.hosts.len(), v.keys.len(), v.tunnels.len())
    } else {
        format!("Synced {} hosts, {} keys, {} tunnels", v.hosts.len(), v.keys.len(), v.tunnels.len())
    }
}

/// Base (trạng thái lần sync trước) để merge 3-way.
fn load_base(path: &std::path::Path, master: &str) -> Option<sync::Vault> {
    let data = std::fs::read(path).ok()?;
    let json = sync::decrypt(&data, master).ok()?;
    serde_json::from_slice(&json).ok()
}
fn save_base(path: &std::path::Path, master: &str, vault: &sync::Vault) {
    if let Ok(json) = serde_json::to_vec(vault) {
        if let Ok(enc) = sync::encrypt(&json, master) {
            let _ = std::fs::write(path, enc);
        }
    }
}

/// Sao lưu dữ liệu đang có trên máy (mã hoá bằng master) trước khi áp dữ liệu từ
/// cloud xuống: `backups/<thời gian>-<lý do>.enc`, giữ 30 bản mới nhất.
fn backup_local(base_path: &std::path::Path, master: &str, vault: &sync::Vault, reason: &str) -> anyhow::Result<()> {
    let dir = base_path.with_file_name("backups");
    std::fs::create_dir_all(&dir)?;
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let enc = sync::encrypt(&serde_json::to_vec(vault)?, master)?;
    std::fs::write(dir.join(format!("{ts}-{reason}.enc")), enc)?;
    let mut files: Vec<_> = std::fs::read_dir(&dir)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    files.sort();
    while files.len() > 30 {
        let _ = std::fs::remove_file(files.remove(0));
    }
    Ok(())
}

/// Áp Vault vào DB + keychain (import_all xoá bảng rồi chèn lại nên tôn trọng xoá;
/// set secret; xoá secret của record đã bị bỏ).
async fn apply_vault(
    db: &SqlitePool,
    vault: &sync::Vault,
    prev_secret_keys: &std::collections::HashSet<String>,
) -> anyhow::Result<()> {
    // Bọc khoá file trước khi đụng vào DB: keychain lỗi thì chưa có gì thay đổi.
    let files = match &vault.files {
        Some(fs) => {
            let mut out = fs.clone();
            for f in &mut out {
                f.key = vaultfiles::wrap_key(&f.key, &f.blob)?;
            }
            Some(out)
        }
        None => None,
    };
    db::import_all(
        db, &vault.hosts, &vault.groups, &vault.keys, &vault.tunnels,
        &vault.entries, &vault.folders, &vault.buckets,
    )
    .await?;
    // Dữ liệu database: vault thiếu trường (bản cũ ghi / bản lịch sử cũ) → giữ nguyên trên máy.
    if let Some(conns) = &vault.db_connections {
        db::import_db_connections(db, conns, vault.db_groups.as_deref().unwrap_or_default()).await?;
    }
    if let Some(files) = &files {
        db::import_vault_files(db, files).await?;
    }
    let keep = |k: &str| {
        vault.secrets.contains_key(k)
            || match &vault.db_secrets {
                Some(m) => m.contains_key(k),
                None => k.starts_with(&keychain::db_password("")),
            }
    };
    for k in prev_secret_keys {
        if !keep(k) {
            let _ = keychain::delete_secret(k);
        }
    }
    for (acc, val) in vault.secrets.iter().chain(vault.db_secrets.iter().flatten()) {
        keychain::set_secret(acc, val)?;
    }
    Ok(())
}

/// Thay toàn bộ dữ liệu trên máy bằng `vault` (sao lưu bản cũ trước).
async fn replace_local(
    db: &SqlitePool,
    base_path: &std::path::Path,
    master: &str,
    vault: &sync::Vault,
    reason: &str,
) -> anyhow::Result<()> {
    let local = build_vault(db).await?;
    backup_local(base_path, master, &local, reason)?;
    let prev: std::collections::HashSet<String> =
        local.secrets.keys().chain(local.db_secrets.iter().flat_map(|m| m.keys())).cloned().collect();
    apply_vault(db, vault, &prev).await?;
    vaultfiles::tidy(db, &vaultfiles::dir(base_path)).await
}

fn guard_err(direction: &str, details: &str) -> anyhow::Error {
    anyhow::anyhow!("{GUARD}{direction}|{details}")
}

/// Đẩy lên GitHub với merge 3-way. `force` = bỏ qua chốt chặn mất dữ liệu.
async fn do_push(
    db: &SqlitePool,
    master: &str,
    pat: &str,
    owner: &str,
    repo: &str,
    base_path: &std::path::Path,
    force: bool,
) -> anyhow::Result<PushOutcome> {
    let local = build_vault(db).await?;
    let Some((content_b64, remote_sha)) = sync::get_vault(pat, owner, repo).await? else {
        upload_files(db, base_path, (pat, owner, repo), &local, None).await?;
        let content = encode_vault(&local, master)?;
        let new_sha = sync::put_vault(pat, owner, repo, &content, None, "Termez vault update").await?;
        save_base(base_path, master, &local);
        set_last_sha(base_path, &new_sha)?;
        return Ok(PushOutcome::Pushed(vault_summary(&local)));
    };
    let remote = decode_vault(&content_b64, master)?;
    let out = if get_last_sha(base_path)?.as_deref() == Some(remote_sha.as_str()) {
        // Remote chưa đổi từ lần sync trước của thư mục này → đẩy local.
        let mut local = local;
        sync::fill_files(&mut local, &remote.files);
        local
    } else {
        // Remote đã đổi → merge; merge có thể xoá dữ liệu trên máy → chặn trước.
        let base = load_base(base_path, master).unwrap_or_default();
        let merged = sync::merge_vaults(&base, &local, &remote);
        if !force {
            if let Some(loss) = sync::mass_loss(&local, &merged) {
                return Err(guard_err("pull", &loss));
            }
        }
        if merged != local {
            replace_local(db, base_path, master, &merged, "before-merge").await?;
            spawn_fetch_files(db, base_path, pat, owner, repo);
        }
        merged
    };
    if !force {
        if let Some(loss) = sync::mass_loss(&remote, &out) {
            return Err(guard_err("push", &loss));
        }
    }
    upload_files(db, base_path, (pat, owner, repo), &out, Some(&remote)).await?;
    let content = encode_vault(&out, master)?;
    let new_sha = sync::put_vault(pat, owner, repo, &content, Some(remote_sha), "Termez vault update").await?;
    save_base(base_path, master, &out);
    set_last_sha(base_path, &new_sha)?;
    Ok(PushOutcome::Pushed(vault_summary(&out)))
}

/// Kéo về với merge 3-way; nếu local có thay đổi thì đẩy kết quả merge lên để hai
/// bên hội tụ. `force` = bỏ qua chốt chặn mất dữ liệu.
async fn do_pull(
    db: &SqlitePool,
    master: &str,
    pat: &str,
    owner: &str,
    repo: &str,
    base_path: &std::path::Path,
    force: bool,
) -> anyhow::Result<PullOutcome> {
    let Some((content_b64, remote_sha)) = sync::get_vault(pat, owner, repo).await? else {
        return Ok(PullOutcome::UpToDate);
    };
    if get_last_sha(base_path)?.as_deref() == Some(remote_sha.as_str()) {
        return Ok(PullOutcome::UpToDate);
    }
    let remote = decode_vault(&content_b64, master)?;
    let local = build_vault(db).await?;
    let base = load_base(base_path, master).unwrap_or_default();
    let merged = sync::merge_vaults(&base, &local, &remote);
    if !force {
        if let Some(loss) = sync::mass_loss(&local, &merged) {
            return Err(guard_err("pull", &loss));
        }
    }
    if merged != local {
        replace_local(db, base_path, master, &merged, "before-pull").await?;
        spawn_fetch_files(db, base_path, pat, owner, repo);
    }

    if merged != remote {
        // Local có thay đổi chưa lên remote → đẩy kết quả merge để hội tụ.
        if !force {
            if let Some(loss) = sync::mass_loss(&remote, &merged) {
                return Err(guard_err("push", &loss));
            }
        }
        upload_files(db, base_path, (pat, owner, repo), &merged, Some(&remote)).await?;
        let content = encode_vault(&merged, master)?;
        match sync::put_vault(pat, owner, repo, &content, Some(remote_sha.clone()), "Termez vault merge").await {
            Ok(new_sha) => {
                save_base(base_path, master, &merged);
                set_last_sha(base_path, &new_sha)?;
            }
            Err(_) => {
                // Remote lại đổi giữa chừng → để lần sau merge tiếp; base = merged.
                save_base(base_path, master, &merged);
                set_last_sha(base_path, &remote_sha)?;
            }
        }
    } else {
        save_base(base_path, master, &merged);
        set_last_sha(base_path, &remote_sha)?;
    }
    Ok(PullOutcome::Pulled)
}

/// Bị chốt chặn → tạm dừng auto-sync và báo giao diện hỏi người dùng.
fn handle_guard(app: &AppHandle, state: &AppState, err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    let Some(rest) = msg.strip_prefix(GUARD) else { return false };
    let (direction, details) = rest.split_once('|').unwrap_or(("push", rest));
    state.sync_paused.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = app.emit("sync:guard", serde_json::json!({ "direction": direction, "details": details }));
    true
}

/// Lên lịch auto-backup (debounce 3s) sau mỗi thay đổi dữ liệu.
pub fn schedule_autosync(app: AppHandle, state: &AppState) {
    if sync_disabled()
        || state.sync_paused.load(std::sync::atomic::Ordering::Relaxed)
        || keychain::get_secret(SYNC_AUTO).ok().flatten().as_deref() != Some("1")
    {
        return;
    }
    state.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
    let pool = state.db.clone();
    let dirty = state.dirty.clone();
    let paused = state.sync_paused.clone();
    let base_path = state.sync_base_path.clone();
    let mut guard = state.autosync.lock().unwrap();
    if let Some(h) = guard.take() {
        h.abort();
    }
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let (master, pat, repo) = match (
            keychain::get_secret(SYNC_MASTER).ok().flatten(),
            keychain::get_secret(SYNC_PAT).ok().flatten(),
            keychain::get_secret(SYNC_REPO).ok().flatten(),
        ) {
            (Some(m), Some(p), Some(r)) => (m, p, r),
            _ => return,
        };
        let Ok((owner, r)) = sync::parse_repo(&repo) else {
            return;
        };
        match do_push(&pool, &master, &pat, &owner, &r, &base_path, false).await {
            Ok(PushOutcome::Pushed(msg)) => {
                dirty.store(false, std::sync::atomic::Ordering::Relaxed);
                let _ = app.emit("sync:auto", serde_json::json!({ "ok": true, "message": msg }));
            }
            Err(err) => {
                let text = err.to_string();
                if let Some(rest) = text.strip_prefix(GUARD) {
                    let (direction, details) = rest.split_once('|').unwrap_or(("push", rest));
                    paused.store(true, std::sync::atomic::Ordering::Relaxed);
                    let _ = app.emit("sync:guard", serde_json::json!({ "direction": direction, "details": details }));
                } else {
                    let _ = app.emit("sync:auto", serde_json::json!({ "ok": false, "message": text }));
                }
            }
        }
    });
    *guard = Some(handle.abort_handle());
}

/// Auto-pull (gọi lúc khởi động + định kỳ). Trả về trạng thái để UI hiển thị.
#[tauri::command]
pub async fn sync_auto_pull(app: AppHandle, state: State<'_, AppState>) -> R<String> {
    if sync_disabled() {
        return Ok("disabled".into());
    }
    if state.sync_paused.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok("paused".into());
    }
    if keychain::get_secret(SYNC_AUTO).map_err(e)?.as_deref() != Some("1") {
        return Ok("disabled".into());
    }
    let (master, pat, repo) = match (
        keychain::get_secret(SYNC_MASTER).map_err(e)?,
        keychain::get_secret(SYNC_PAT).map_err(e)?,
        keychain::get_secret(SYNC_REPO).map_err(e)?,
    ) {
        (Some(m), Some(p), Some(r)) => (m, p, r),
        _ => return Ok("disabled".into()),
    };
    let (owner, r) = sync::parse_repo(&repo).map_err(e)?;
    match do_pull(&state.db, &master, &pat, &owner, &r, &state.sync_base_path, false).await {
        Ok(PullOutcome::UpToDate) => Ok("uptodate".into()),
        Ok(PullOutcome::Pulled) => {
            state.dirty.store(false, std::sync::atomic::Ordering::Relaxed);
            let _ = app.emit("sync:pulled", ());
            Ok("pulled".into())
        }
        Err(err) if handle_guard(&app, &state, &err) => Ok("paused".into()),
        Err(err) => Err(e(err)),
    }
}

/// Người dùng chọn sau khi bị chặn: "local" = giữ dữ liệu máy này và ghi đè cloud;
/// "remote" = thay dữ liệu máy này bằng bản trên cloud (bản cũ được sao lưu).
#[tauri::command]
pub async fn sync_resolve_conflict(app: AppHandle, state: State<'_, AppState>, choice: String) -> R<String> {
    ensure_sync_enabled()?;
    let master = keychain::get_secret(SYNC_MASTER)
        .map_err(e)?
        .ok_or_else(|| "Auto-sync master password not set".to_string())?;
    let (pat, owner, repo) = sync_creds()?;
    let base = &state.sync_base_path;
    let remote = sync::get_vault(&pat, &owner, &repo).await.map_err(e)?;
    if choice == "local" {
        let local = build_vault(&state.db).await.map_err(e)?;
        upload_files(&state.db, base, (&pat, &owner, &repo), &local, None).await.map_err(e)?;
        let content = encode_vault(&local, &master).map_err(e)?;
        let new_sha = sync::put_vault(&pat, &owner, &repo, &content, remote.map(|r| r.1), "Termez vault update (kept this device)")
            .await
            .map_err(e)?;
        save_base(base, &master, &local);
        set_last_sha(base, &new_sha).map_err(e)?;
        state.sync_paused.store(false, std::sync::atomic::Ordering::Relaxed);
        state.dirty.store(false, std::sync::atomic::Ordering::Relaxed);
        Ok("kept-local".into())
    } else {
        let (content_b64, remote_sha) = remote.ok_or_else(|| "No vault in the repo".to_string())?;
        let vault = decode_vault(&content_b64, &master).map_err(e)?;
        replace_local(&state.db, base, &master, &vault, "before-use-cloud").await.map_err(e)?;
        spawn_fetch_files(&state.db, base, &pat, &owner, &repo);
        save_base(base, &master, &vault);
        set_last_sha(base, &remote_sha).map_err(e)?;
        state.sync_paused.store(false, std::sync::atomic::Ordering::Relaxed);
        state.dirty.store(false, std::sync::atomic::Ordering::Relaxed);
        let _ = app.emit("sync:pulled", ());
        Ok("used-remote".into())
    }
}

#[tauri::command]
pub async fn sync_save_config(
    _state: State<'_, AppState>,
    pat: Option<String>,
    repo: String,
) -> R<()> {
    ensure_sync_enabled()?;
    keychain::set_secret(SYNC_REPO, &repo).map_err(e)?;
    if let Some(p) = pat {
        if !p.is_empty() {
            keychain::set_secret(SYNC_PAT, &p).map_err(e)?;
        }
    }
    Ok(())
}

fn sync_creds() -> R<(String, String, String)> {
    let pat = keychain::get_secret(SYNC_PAT)
        .map_err(e)?
        .ok_or_else(|| "GitHub token not saved".to_string())?;
    let repo = keychain::get_secret(SYNC_REPO)
        .map_err(e)?
        .ok_or_else(|| "Repo not saved".to_string())?;
    let (owner, r) = sync::parse_repo(&repo).map_err(e)?;
    Ok((pat, owner, r))
}

/// Master password: nhập tay, hoặc lấy từ keychain nếu đã bật auto-sync.
fn sync_master(master: Option<String>) -> R<String> {
    match master.filter(|m| !m.is_empty()) {
        Some(m) => Ok(m),
        None => keychain::get_secret(SYNC_MASTER)
            .map_err(e)?
            .ok_or_else(|| "Enter your master password.".to_string()),
    }
}

/// Backup tay. Bị chốt chặn → trả lỗi "SYNC_GUARD|…" để giao diện hỏi; `force` để đẩy.
#[tauri::command]
pub async fn sync_push(state: State<'_, AppState>, master: String, force: Option<bool>) -> R<String> {
    ensure_sync_enabled()?;
    let (pat, owner, repo) = sync_creds()?;
    match do_push(&state.db, &master, &pat, &owner, &repo, &state.sync_base_path, force.unwrap_or(false))
        .await
        .map_err(e)?
    {
        PushOutcome::Pushed(msg) => {
            state.dirty.store(false, std::sync::atomic::Ordering::Relaxed);
            state.sync_paused.store(false, std::sync::atomic::Ordering::Relaxed);
            Ok(msg)
        }
    }
}

/// Restore tay = thay dữ liệu máy này bằng bản mới nhất trên cloud (bản cũ được sao lưu).
#[tauri::command]
pub async fn sync_pull(state: State<'_, AppState>, master: String) -> R<String> {
    ensure_sync_enabled()?;
    let (pat, owner, repo) = sync_creds()?;
    let Some((content_b64, sha)) = sync::get_vault(&pat, &owner, &repo).await.map_err(e)? else {
        return Err("No vault.enc in repo yet (never backed up?)".into());
    };
    let vault = decode_vault(&content_b64, &master).map_err(e)?;
    replace_local(&state.db, &state.sync_base_path, &master, &vault, "before-restore").await.map_err(e)?;
    spawn_fetch_files(&state.db, &state.sync_base_path, &pat, &owner, &repo);
    set_last_sha(&state.sync_base_path, &sha).map_err(e)?;
    save_base(&state.sync_base_path, &master, &vault);
    state.dirty.store(false, std::sync::atomic::Ordering::Relaxed);
    state.sync_paused.store(false, std::sync::atomic::Ordering::Relaxed);
    Ok(format!(
        "Restored {} hosts, {} keys, {} tunnels",
        vault.hosts.len(),
        vault.keys.len(),
        vault.tunnels.len()
    ))
}

// ---- Lịch sử phiên bản (khôi phục bản cũ) ----

#[tauri::command]
pub async fn sync_history(_state: State<'_, AppState>) -> R<Vec<sync::VaultVersion>> {
    ensure_sync_enabled()?;
    let (pat, owner, repo) = sync_creds()?;
    sync::list_versions(&pat, &owner, &repo).await.map_err(e)
}

#[tauri::command]
pub async fn sync_preview_version(
    _state: State<'_, AppState>,
    commit: String,
    master: Option<String>,
) -> R<sync::VaultSummary> {
    ensure_sync_enabled()?;
    let master = sync_master(master)?;
    let (pat, owner, repo) = sync_creds()?;
    let b64 = sync::get_vault_at(&pat, &owner, &repo, &commit).await.map_err(e)?;
    Ok(decode_vault(&b64, &master).map_err(e)?.summary())
}

/// Khôi phục một phiên bản cũ: sao lưu bản trên máy, ghi phiên bản đó vào máy rồi
/// đẩy lên thành commit mới (lịch sử repo giữ nguyên).
#[tauri::command]
pub async fn sync_restore_version(
    app: AppHandle,
    state: State<'_, AppState>,
    commit: String,
    master: Option<String>,
) -> R<String> {
    ensure_sync_enabled()?;
    let master = sync_master(master)?;
    let (pat, owner, repo) = sync_creds()?;
    let b64 = sync::get_vault_at(&pat, &owner, &repo, &commit).await.map_err(e)?;
    let mut vault = decode_vault(&b64, &master).map_err(e)?;
    // Phiên bản từ trước khi có file đính kèm → giữ file của các entry còn tồn tại.
    sync::fill_files(&mut vault, &vaultfiles::to_sync(&state.db).await.map_err(e)?);
    let base = &state.sync_base_path;
    replace_local(&state.db, base, &master, &vault, "before-version-restore").await.map_err(e)?;
    spawn_fetch_files(&state.db, base, &pat, &owner, &repo);
    upload_files(&state.db, base, (&pat, &owner, &repo), &vault, None).await.map_err(e)?;
    let current = sync::get_vault(&pat, &owner, &repo).await.map_err(e)?.map(|c| c.1);
    let short = &commit[..commit.len().min(8)];
    let content = encode_vault(&vault, &master).map_err(e)?;
    let new_sha = sync::put_vault(&pat, &owner, &repo, &content, current, &format!("Termez vault restore (from {short})"))
        .await
        .map_err(e)?;
    save_base(base, &master, &vault);
    set_last_sha(base, &new_sha).map_err(e)?;
    state.dirty.store(false, std::sync::atomic::Ordering::Relaxed);
    state.sync_paused.store(false, std::sync::atomic::Ordering::Relaxed);
    let _ = app.emit("sync:pulled", ());
    let s = vault.summary();
    Ok(format!(
        "Restored {short}: {} hosts, {} keys, {} vault entries, {} storage connections",
        s.hosts, s.keys, s.entries, s.buckets
    ))
}

#[tauri::command]
pub async fn sftp_close(state: State<'_, AppState>, endpoint: String) -> R<()> {
    state.sftp.close(&endpoint).await;
    Ok(())
}

#[tauri::command]
pub async fn fs_list(
    state: State<'_, AppState>,
    endpoint: String,
    path: String,
) -> R<Vec<FileEntry>> {
    state.sftp.list(&endpoint, &path).await.map_err(e)
}

#[tauri::command]
pub async fn fs_home(state: State<'_, AppState>, endpoint: String) -> R<String> {
    state.sftp.home(&endpoint).await.map_err(e)
}

#[tauri::command]
pub async fn fs_mkdir(state: State<'_, AppState>, endpoint: String, path: String) -> R<()> {
    state.sftp.mkdir(&endpoint, &path).await.map_err(e)
}

#[tauri::command]
pub async fn fs_rename(
    state: State<'_, AppState>,
    endpoint: String,
    from: String,
    to: String,
) -> R<()> {
    state.sftp.rename(&endpoint, &from, &to).await.map_err(e)
}

#[tauri::command]
pub async fn fs_delete(
    state: State<'_, AppState>,
    endpoint: String,
    path: String,
    is_dir: bool,
) -> R<()> {
    state.sftp.remove(&endpoint, &path, is_dir).await.map_err(e)
}

#[tauri::command]
pub async fn sftp_transfer(
    app: AppHandle,
    state: State<'_, AppState>,
    src_endpoint: String,
    src_path: String,
    dst_endpoint: String,
    dst_path: String,
) -> R<String> {
    let job_id = uuid::Uuid::new_v4().to_string();
    state.sftp.clone().spawn_transfer(
        app,
        job_id.clone(),
        src_endpoint,
        src_path,
        dst_endpoint,
        dst_path,
    );
    Ok(job_id)
}

#[tauri::command]
pub async fn ssh_send(state: State<'_, AppState>, id: String, data: String) -> R<()> {
    state.ssh.send(&id, data.into_bytes()).await.map_err(e)
}

#[tauri::command]
pub async fn ssh_resize(state: State<'_, AppState>, id: String, cols: u32, rows: u32) -> R<()> {
    state.ssh.resize(&id, cols, rows).await.map_err(e)
}

#[tauri::command]
pub async fn ssh_disconnect(state: State<'_, AppState>, id: String) -> R<()> {
    state.ssh.disconnect(&id).await.map_err(e)
}


// ----- Databases (MySQL/MariaDB, PostgreSQL…) -----

#[tauri::command]
pub async fn get_db_connections(state: State<'_, AppState>) -> R<Vec<db::DbConnection>> {
    db::list_db_connections(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn upsert_db_connection(
    app: AppHandle,
    state: State<'_, AppState>,
    input: db::DbConnectionInput,
) -> R<db::DbConnection> {
    let id = input.id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let conn = db::upsert_db_connection(&state.db, &input, &id).await.map_err(e)?;
    if let Some(pw) = input.password.as_deref().filter(|p| !p.is_empty()) {
        keychain::set_secret(&keychain::db_password(&id), pw).map_err(e)?;
    }
    schedule_autosync(app, &state);
    Ok(conn)
}

#[tauri::command]
pub async fn get_db_groups(state: State<'_, AppState>) -> R<Vec<db::DbGroup>> {
    db::list_db_groups(&state.db).await.map_err(e)
}

#[tauri::command]
pub async fn upsert_db_group(app: AppHandle, state: State<'_, AppState>, id: Option<String>, name: String) -> R<db::DbGroup> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Group name is required".into());
    }
    let g = db::upsert_db_group(&state.db, id.as_deref(), name).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(g)
}

#[tauri::command]
pub async fn delete_db_group(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    db::delete_db_group(&state.db, &id).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

#[tauri::command]
pub async fn set_db_connection_group(app: AppHandle, state: State<'_, AppState>, id: String, group_id: Option<String>) -> R<()> {
    db::set_db_connection_group(&state.db, &id, group_id.as_deref()).await.map_err(e)?;
    schedule_autosync(app, &state);
    Ok(())
}

#[tauri::command]
pub async fn delete_db_connection(app: AppHandle, state: State<'_, AppState>, id: String) -> R<()> {
    db::delete_db_connection(&state.db, &id).await.map_err(e)?;
    keychain::delete_secret(&keychain::db_password(&id)).ok();
    schedule_autosync(app, &state);
    Ok(())
}

/// Dựng thông số kết nối; nếu đi qua SSH thì mở tunnel (cổng local ngẫu nhiên)
/// và trả kèm handle để huỷ tunnel khi phiên đóng.
async fn db_connect_spec(
    pool: &SqlitePool,
    c: &db::DbConnection,
    password: String,
) -> R<(crate::dbclient::ConnectSpec, Option<tokio::task::AbortHandle>)> {
    let mut spec = crate::dbclient::ConnectSpec {
        kind: c.kind.clone(),
        host: c.host.clone(),
        port: c.port as u16,
        tls_host: c.host.clone(),
        username: c.username.clone(),
        password,
        database: c.database.clone(),
        ssl_mode: c.ssl_mode.clone(),
        read_only: c.read_only,
        options: c.options.clone(),
    };
    let mut tunnel = None;
    if let Some(host_id) = c.ssh_host_id.as_deref().filter(|h| !h.is_empty()) {
        let host = db::get_host(pool, host_id).await.map_err(|err| {
            if err.to_string().contains("no rows") {
                "The SSH host used for this connection's tunnel no longer exists — edit the connection and pick a host again.".to_string()
            } else {
                err.to_string()
            }
        })?;
        let ssh = resolve_connect(pool, &host, false).await?;
        let (port, abort) = crate::tunnel::forward_ephemeral(ssh, c.host.clone(), c.port as u16)
            .await
            .map_err(e)?;
        spec.host = "127.0.0.1".into();
        spec.port = port;
        tunnel = Some(abort);
    }
    Ok((spec, tunnel))
}

/// Thông số từ form (chưa lưu) → kết nối + mật khẩu. Mật khẩu để trống khi sửa →
/// dùng mật khẩu đã lưu trong keychain.
fn db_input_conn(input: &db::DbConnectionInput) -> R<(db::DbConnection, String)> {
    let password = match input.password.clone().filter(|p| !p.is_empty()) {
        Some(p) => p,
        None => match &input.id {
            Some(id) => keychain::get_secret(&keychain::db_password(id)).map_err(e)?.unwrap_or_default(),
            None => String::new(),
        },
    };
    let c = db::DbConnection {
        id: input.id.clone().unwrap_or_default(),
        name: input.name.clone(),
        kind: input.kind.clone(),
        host: input.host.clone(),
        port: input.port,
        username: input.username.clone(),
        database: input.database.clone(),
        ssh_host_id: input.ssh_host_id.clone(),
        ssl_mode: input.ssl_mode.clone(),
        read_only: input.read_only,
        options: input.options.clone(),
        group_id: input.group_id.clone(),
        created_at: 0,
        updated_at: 0,
    };
    Ok((c, password))
}

/// Thử kết nối với thông số đang nhập trong form. Trả về phiên bản server.
#[tauri::command]
pub async fn db_test(state: State<'_, AppState>, input: db::DbConnectionInput) -> R<String> {
    let (c, password) = db_input_conn(&input)?;
    let (spec, tunnel) = db_connect_spec(&state.db, &c, password).await?;
    let res = crate::dbclient::test(&spec).await;
    if let Some(t) = tunnel {
        t.abort();
    }
    res.map_err(e)
}

/// Danh sách database trên server (cho ô chọn database trong form).
#[tauri::command]
pub async fn db_list_databases(state: State<'_, AppState>, input: db::DbConnectionInput) -> R<Vec<String>> {
    let (mut c, password) = db_input_conn(&input)?;
    // Database đang gõ có thể chưa tồn tại / gõ dở → liệt kê từ database mặc định.
    // (PostgreSQL bắt buộc vào một database: thử cái đang gõ trước, lỗi thì "postgres".)
    let typed = c.database.take().filter(|d| !d.is_empty());
    if c.kind == "postgres" && typed.is_some() {
        c.database = typed;
        let (spec, tunnel) = db_connect_spec(&state.db, &c, password.clone()).await?;
        let res = crate::dbclient::list_databases(&spec).await;
        if let Some(t) = tunnel {
            t.abort();
        }
        if let Ok(list) = res {
            return Ok(list);
        }
        c.database = None;
    }
    let (spec, tunnel) = db_connect_spec(&state.db, &c, password).await?;
    let res = crate::dbclient::list_databases(&spec).await;
    if let Some(t) = tunnel {
        t.abort();
    }
    res.map_err(e)
}

#[tauri::command]
pub async fn db_open(state: State<'_, AppState>, conn_id: String) -> R<crate::dbclient::SessionInfo> {
    let c = db::get_db_connection(&state.db, &conn_id).await.map_err(e)?;
    let password = keychain::get_secret(&keychain::db_password(&conn_id)).map_err(e)?.unwrap_or_default();
    let (spec, tunnel) = db_connect_spec(&state.db, &c, password).await?;
    state.dbc.open(spec, tunnel).await.map_err(e)
}

#[tauri::command]
pub async fn db_close(state: State<'_, AppState>, session_id: String) -> R<()> {
    state.dbc.close(&session_id).await;
    Ok(())
}

#[tauri::command]
pub async fn db_tree(
    state: State<'_, AppState>,
    session_id: String,
    path: Vec<String>,
) -> R<Vec<crate::dbclient::TreeNode>> {
    state.dbc.tree(&session_id, &path).await.map_err(e)
}

#[tauri::command]
pub async fn db_query(
    state: State<'_, AppState>,
    session_id: String,
    database: Option<String>,
    sql: String,
    limit: Option<u32>,
) -> R<crate::dbclient::QueryOutput> {
    let limit = limit.unwrap_or(1000).clamp(1, 100_000) as usize;
    state.dbc.query(&session_id, database, &sql, limit).await.map_err(e)
}

/// Một lần đo cho màn Monitor database (gọi định kỳ từ giao diện).
#[tauri::command]
pub async fn db_monitor(
    state: State<'_, AppState>,
    session_id: String,
    breakdown: Option<bool>,
) -> R<crate::dbclient::MonitorSnapshot> {
    state.dbc.monitor(&session_id, breakdown.unwrap_or(false)).await.map_err(e)
}

/// Dung lượng + số dòng từng bảng của một database (popup Disk usage của Monitor).
#[tauri::command]
pub async fn db_table_sizes(state: State<'_, AppState>, session_id: String, database: String) -> R<crate::dbclient::TableSizes> {
    state.dbc.table_sizes(&session_id, &database).await.map_err(e)
}

/// Huỷ một query / client từ bảng hoạt động của Monitor (không cho phép khi read-only).
#[tauri::command]
pub async fn db_monitor_kill(state: State<'_, AppState>, session_id: String, target: String) -> R<()> {
    state.dbc.monitor_kill(&session_id, &target).await.map_err(e)
}

#[tauri::command]
pub async fn db_cancel(state: State<'_, AppState>, session_id: String) -> R<()> {
    state.dbc.cancel(&session_id).await.map_err(e)
}

#[cfg(test)]
mod sync_state_tests {
    use super::*;

    fn tmp() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("termez-sync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn last_sha_is_per_data_dir() {
        let a = tmp().join("sync-base.enc");
        let b = tmp().join("sync-base.enc");
        // Thư mục mới (chưa có base) → không có mốc, KHÔNG đọc mốc dùng chung trong keychain.
        assert_eq!(get_last_sha(&a).unwrap(), None);
        set_last_sha(&a, "abc123").unwrap();
        assert_eq!(get_last_sha(&a).unwrap().as_deref(), Some("abc123"));
        assert_eq!(get_last_sha(&b).unwrap(), None, "thư mục khác không thấy mốc của a");
    }

    #[test]
    fn corrupt_state_is_an_error_not_none() {
        let a = tmp().join("sync-base.enc");
        std::fs::write(sync_state_path(&a), "{not json").unwrap();
        assert!(get_last_sha(&a).is_err(), "đọc lỗi phải dừng sync, không coi là chưa có mốc");
    }

    #[test]
    fn backups_keep_newest_30() {
        let base = tmp().join("sync-base.enc");
        let dir = base.with_file_name("backups");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..35 {
            std::fs::write(dir.join(format!("{:010}-old.enc", i)), b"x").unwrap();
        }
        backup_local(&base, "pw", &sync::Vault::default(), "test").unwrap();
        let n = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(n, 30);
        assert!(!dir.join(format!("{:010}-old.enc", 0)).exists(), "bản cũ nhất bị xoá");
    }
}

/// Tái hiện sự cố 10-01 với một GitHub giả (không đụng repo thật): instance lạ /
/// dữ liệu gần rỗng không được phép xoá vault trên cloud hay dữ liệu trên máy.
#[cfg(test)]
mod sync_guard_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const MASTER: &str = "test-master";

    // ---- GitHub Contents API giả (chạy trên thread riêng, dùng chung cho mọi test) ----
    static FILES: Mutex<Option<HashMap<String, (String, String)>>> = Mutex::new(None);
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    fn mock_github() {
        sync::TEST_API_BASE.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().unwrap();
                rt.block_on(async move {
                    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    tx.send(l.local_addr().unwrap().port()).unwrap();
                    loop {
                        let (sock, _) = l.accept().await.unwrap();
                        tokio::spawn(handle(sock));
                    }
                });
            });
            format!("http://127.0.0.1:{}", rx.recv().unwrap())
        });
    }

    async fn handle(mut sock: tokio::net::TcpStream) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        let head_end = loop {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let len: usize = head
            .lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
            .unwrap_or(0);
        while buf.len() < head_end + len {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let mut first = head.lines().next().unwrap_or("").split(' ');
        let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
        let key = path.split('?').next().unwrap_or("").to_string();
        let (code, body) = {
            let mut g = FILES.lock().unwrap();
            let files = g.get_or_insert_with(HashMap::new);
            match method {
                // Như GitHub thật: Contents API có thể trả nội dung đã bị đổi bảng mã (vault nhị
                // phân bị đoán nhầm là UTF-16), chỉ Blob API mới đúng từng byte.
                "GET" if key.contains("/git/blobs/") => {
                    let want = key.rsplit('/').next().unwrap_or("");
                    match files.values().find(|f| f.1 == want) {
                        Some((c, sha)) => (200, serde_json::json!({ "content": c, "sha": sha, "encoding": "base64" })),
                        None => (404, serde_json::json!({})),
                    }
                }
                "GET" => match files.get(&key) {
                    Some((_, sha)) => (200, serde_json::json!({ "content": "bWFuZ2xlZA==", "sha": sha })),
                    None => (404, serde_json::json!({})),
                },
                "PUT" => {
                    let req: serde_json::Value = serde_json::from_slice(&buf[head_end..]).unwrap();
                    let cur = files.get(&key).map(|f| f.1.clone());
                    if cur.as_deref() != req["sha"].as_str() {
                        (409, serde_json::json!({ "message": "sha mismatch" }))
                    } else {
                        let sha = format!("blob{}", SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                        files.insert(key, (req["content"].as_str().unwrap().to_string(), sha.clone()));
                        (200, serde_json::json!({ "content": { "sha": sha } }))
                    }
                }
                _ => (405, serde_json::json!({})),
            }
        };
        let body = body.to_string();
        let resp = format!(
            "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
    }

    // ---- Dữ liệu thử ----

    fn host(id: &str) -> db::Host {
        db::Host {
            id: id.into(),
            group_id: None,
            label: id.into(),
            address: "10.0.0.1".into(),
            port: 22,
            username: "u".into(),
            auth_type: "key".into(),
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
            created_at: 1,
            updated_at: 1,
        }
    }

    /// Một "thư mục dữ liệu" (một instance Termez) với các host cho trước.
    async fn instance(hosts: &[&str]) -> (SqlitePool, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("termez-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pool = db::init_pool(&dir.join("termez.db")).await.unwrap();
        let hs: Vec<db::Host> = hosts.iter().map(|h| host(&format!("{h}-{}", uuid::Uuid::new_v4()))).collect();
        db::import_all(&pool, &hs, &[], &[], &[], &[], &[], &[]).await.unwrap();
        (pool, dir.join("sync-base.enc"))
    }

    fn repo() -> String {
        format!("r{}", uuid::Uuid::new_v4().simple())
    }

    async fn remote_hosts(repo: &str) -> usize {
        let (b64, _) = sync::get_vault("pat", "me", repo).await.unwrap().unwrap();
        decode_vault(&b64, MASTER).unwrap().hosts.len()
    }

    /// Xoá các secret `dbpass:` tạo trong test khỏi keychain (kể cả khi test fail).
    struct SecretCleanup(Vec<String>);
    impl Drop for SecretCleanup {
        fn drop(&mut self) {
            for a in &self.0 {
                let _ = keychain::delete_secret(a);
            }
        }
    }
    fn db_conn(id: &str, name: &str) -> db::DbConnection {
        db::DbConnection {
            id: id.into(),
            name: name.into(),
            kind: "postgres".into(),
            host: "db.internal".into(),
            port: 5432,
            username: "app".into(),
            database: Some("shop".into()),
            ssh_host_id: None,
            ssl_mode: "prefer".into(),
            read_only: true,
            options: None,
            group_id: Some("g1".into()),
            created_at: 1,
            updated_at: 1,
        }
    }

    /// Kết nối database + mật khẩu đi qua cloud; vault bị một bản cũ (v0.3.x, không
    /// biết database) ghi đè giữa chừng cũng không làm mất kết nối hay mật khẩu.
    #[tokio::test]
    async fn db_connections_sync_and_survive_old_clients() {
        mock_github();
        let repo = repo();
        let id = format!("synctest-{}", uuid::Uuid::new_v4());
        let acc = keychain::db_password(&id);
        let _cleanup = SecretCleanup(vec![acc.clone()]);
        let (a, a_base) = instance(&["h1"]).await;
        let group = db::DbGroup { id: "g1".into(), name: "Prod".into(), created_at: 1 };
        db::import_db_connections(&a, &[db_conn(&id, "orders-db")], &[group]).await.unwrap();
        keychain::set_secret(&acc, "s3cret").unwrap();
        do_push(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();

        let remote = |repo: String| async move {
            let (b64, sha) = sync::get_vault("pat", "me", &repo).await.unwrap().unwrap();
            (decode_vault(&b64, MASTER).unwrap(), sha)
        };
        let (v, _) = remote(repo.clone()).await;
        assert_eq!(v.db_connections.as_ref().map(|c| c[0].name.as_str()), Some("orders-db"));
        assert_eq!(v.db_groups.as_ref().map(Vec::len), Some(1));
        assert_eq!(v.db_secrets.as_ref().and_then(|m| m.get(&acc)).map(String::as_str), Some("s3cret"));
        assert!(v.secrets.keys().all(|k| !k.starts_with("dbpass:")), "mật khẩu DB không nằm trong secrets mà bản cũ thấy");

        // Máy B (bản mới) kéo về: có kết nối + nhóm.
        let (b, b_base) = instance(&[]).await;
        do_pull(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        let conns = db::list_db_connections(&b).await.unwrap();
        assert_eq!((conns.len(), conns[0].group_id.as_deref()), (1, Some("g1")));
        assert_eq!(db::list_db_groups(&b).await.unwrap().len(), 1);

        // Một máy chạy bản cũ sửa host rồi đẩy: vault mới không còn trường db_*.
        let (mut old, sha) = remote(repo.clone()).await;
        old.db_connections = None;
        old.db_groups = None;
        old.db_secrets = None;
        old.hosts.push(host("from-old-client"));
        sync::put_vault("pat", "me", &repo, &encode_vault(&old, MASTER).unwrap(), Some(sha), "old client")
            .await
            .unwrap();
        assert!(remote(repo.clone()).await.0.db_connections.is_none(), "vault của bản cũ không có trường db_*");

        // A kéo về: nhận host mới, GIỮ kết nối + mật khẩu, và đẩy lại dữ liệu database lên.
        do_pull(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();
        assert_eq!(db::list_db_connections(&a).await.unwrap().len(), 1);
        assert_eq!(keychain::get_secret(&acc).unwrap().as_deref(), Some("s3cret"));
        assert!(db::list_hosts(&a).await.unwrap().iter().any(|h| h.id == "from-old-client"));
        let (v, _) = remote(repo.clone()).await;
        assert_eq!(v.db_connections.as_ref().map(Vec::len), Some(1), "dữ liệu database phải được đẩy lại");

        // B xoá kết nối (xoá thật giữa hai bản mới) → A kéo về thì mất theo.
        db::delete_db_connection(&b, &id).await.unwrap();
        do_pull(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        do_push(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        do_pull(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();
        assert!(db::list_db_connections(&a).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn stray_instance_cannot_wipe_cloud() {
        mock_github();
        let repo = repo();
        let (real, real_base) = instance(&["h1", "h2", "h3", "h4", "h5", "h6", "h7", "h8"]).await;
        do_push(&real, MASTER, "pat", "me", &repo, &real_base, false).await.unwrap();
        assert_eq!(remote_hosts(&repo).await, 8);

        // Đúng như sự cố: instance test (2 host) tin rằng nó đang khớp remote (mốc dùng chung).
        let (stray, stray_base) = instance(&["locktest", "locktest2"]).await;
        std::fs::copy(sync_state_path(&real_base), sync_state_path(&stray_base)).unwrap();
        let err = match do_push(&stray, MASTER, "pat", "me", &repo, &stray_base, false).await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("lần đẩy xoá 8 → 2 host phải bị chặn"),
        };
        assert!(err.starts_with("SYNC_GUARD|push|"), "{err}");
        assert_eq!(remote_hosts(&repo).await, 8, "vault trên cloud phải còn nguyên");

        // Với mốc theo thư mục (instance mới không có mốc) → merge, không mất gì trên cloud.
        let (fresh, fresh_base) = instance(&["locktest"]).await;
        do_push(&fresh, MASTER, "pat", "me", &repo, &fresh_base, false).await.unwrap();
        assert_eq!(remote_hosts(&repo).await, 9, "8 host thật vẫn còn (+1 host của instance mới)");
    }

    #[tokio::test]
    async fn pulling_a_wiped_vault_is_blocked() {
        mock_github();
        let repo = repo();
        let (real, real_base) = instance(&["h1", "h2", "h3", "h4", "h5", "h6", "h7", "h8"]).await;
        do_push(&real, MASTER, "pat", "me", &repo, &real_base, false).await.unwrap();

        // Ai đó đè vault trên cloud bằng bản gần rỗng (đúng commit 172d7d0f của sự cố).
        let (_, cur) = sync::get_vault("pat", "me", &repo).await.unwrap().unwrap();
        let wiped = sync::Vault { hosts: vec![host("locktest"), host("locktest2")], ..Default::default() };
        sync::put_vault("pat", "me", &repo, &encode_vault(&wiped, MASTER).unwrap(), Some(cur), "wipe")
            .await
            .unwrap();

        let err = match do_pull(&real, MASTER, "pat", "me", &repo, &real_base, false).await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("kéo bản rỗng về phải bị chặn"),
        };
        assert!(err.starts_with("SYNC_GUARD|pull|"), "{err}");
        assert_eq!(db::list_hosts(&real).await.unwrap().len(), 8, "dữ liệu trên máy phải còn nguyên");
    }

    #[tokio::test]
    async fn normal_sync_between_devices_still_works() {
        mock_github();
        let repo = repo();
        let (a, a_base) = instance(&["h1", "h2", "h3", "h4"]).await;
        do_push(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();

        // Máy B mới: kéo về đủ 4 host.
        let (b, b_base) = instance(&[]).await;
        do_pull(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        let hosts = db::list_hosts(&b).await.unwrap();
        assert_eq!(hosts.len(), 4);

        // B xoá 1 host rồi đẩy (xoá lẻ không bị chặn); A kéo về còn 3, có backup trước khi áp.
        db::delete_host(&b, &hosts[0].id).await.unwrap();
        do_push(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        do_pull(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();
        assert_eq!(db::list_hosts(&a).await.unwrap().len(), 3);
        assert!(a_base.with_file_name("backups").read_dir().unwrap().count() >= 1, "có bản sao lưu trước khi áp");
    }

    /// File đính kèm: nội dung đi riêng (mã hoá), bản cũ ghi đè vault không làm mất, file
    /// chỉ-trên-máy không bao giờ rời máy, xoá thật thì lan sang máy khác.
    #[tokio::test]
    async fn entry_files_sync_between_devices() {
        mock_github();
        let repo = repo();
        let id = format!("synctest-{}", uuid::Uuid::new_v4());
        let _cleanup = SecretCleanup(vec![keychain::entry_password(&id), keychain::entry_totp(&id)]);
        let (a, a_base) = instance(&["h1"]).await;
        let input: VaultEntryInput = serde_json::from_value(serde_json::json!({ "title": "AWS" })).unwrap();
        db::upsert_entry(&a, &input, &id, false).await.unwrap();
        let src = a_base.with_file_name("prod.pem");
        let secret = a_base.with_file_name("root.pem");
        std::fs::write(&src, b"PRIVATE-KEY-A").unwrap();
        std::fs::write(&secret, b"NEVER-LEAVES").unwrap();
        let a_dir = vaultfiles::dir(&a_base);
        let p = |x: &std::path::Path| vec![x.to_string_lossy().into_owned()];
        vaultfiles::add(&a, &a_dir, &id, &p(&src), false, false).await.unwrap();
        vaultfiles::add(&a, &a_dir, &id, &p(&secret), true, false).await.unwrap();
        do_push(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();

        let on_repo = |repo: String| {
            let g = FILES.lock().unwrap();
            g.as_ref().unwrap().keys().filter(|k| k.contains(&format!("/{repo}/contents/files/"))).count()
        };
        assert_eq!(on_repo(repo.clone()), 1, "chỉ file đồng bộ được đẩy lên");
        let get = |repo: String| async move {
            let (b64, sha) = sync::get_vault("pat", "me", &repo).await.unwrap().unwrap();
            (decode_vault(&b64, MASTER).unwrap(), sha)
        };
        let (v, _) = get(repo.clone()).await;
        assert_eq!(v.files.as_ref().map(Vec::len), Some(1));

        // Đẩy lại khi không đổi file: không tạo thêm gì trên repo.
        do_push(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();
        assert_eq!(on_repo(repo.clone()), 1);

        // Máy B kéo về, tải nội dung, đọc được.
        let (b, b_base) = instance(&[]).await;
        let b_dir = vaultfiles::dir(&b_base);
        do_pull(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        fetch_missing_files(&b, &b_base, "pat", "me", &repo).await.unwrap();
        let f = db::list_vault_files(&b, &id).await.unwrap().remove(0);
        let read = |dir: &std::path::Path, f: &db::VaultFileRow| {
            let key = vaultfiles::unwrap_key(&f.key, &f.blob).unwrap();
            vaultfiles::decrypt_blob(&vaultfiles::read_blob(dir, &f.blob).unwrap().unwrap(), &f.blob, &key).unwrap()
        };
        assert_eq!(read(&b_dir, &f), b"PRIVATE-KEY-A");

        // Bản cũ ghi đè vault (không có trường files) → B giữ nguyên và đẩy lại danh sách.
        let (mut old, sha) = get(repo.clone()).await;
        old.files = None;
        old.hosts.push(host("from-old-client"));
        sync::put_vault("pat", "me", &repo, &encode_vault(&old, MASTER).unwrap(), Some(sha), "old").await.unwrap();
        do_pull(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        assert_eq!(db::list_vault_files(&b, &id).await.unwrap().len(), 1);
        assert_eq!(get(repo.clone()).await.0.files.as_ref().map(Vec::len), Some(1));

        // B thay nội dung → A nhận bản mới; file chỉ-trên-máy của A còn nguyên.
        let newer = b_base.with_file_name("new.pem");
        std::fs::write(&newer, b"PRIVATE-KEY-B").unwrap();
        vaultfiles::replace(&b, &b_dir, &f.id, &newer.to_string_lossy()).await.unwrap();
        do_push(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        do_pull(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();
        fetch_missing_files(&a, &a_base, "pat", "me", &repo).await.unwrap();
        let on_a = db::list_vault_files(&a, &id).await.unwrap();
        assert_eq!(on_a.iter().map(|f| (f.path.as_str(), f.local_only)).collect::<Vec<_>>(), [("prod.pem", false), ("root.pem", true)]);
        assert_eq!(read(&a_dir, &on_a[0]), b"PRIVATE-KEY-B");
        assert_eq!(read(&a_dir, &on_a[1]), b"NEVER-LEAVES");

        // A chuyển sang "chỉ trên máy này" → B mất file, A còn.
        db::set_vault_file_local(&a, &on_a[0].id, true).await.unwrap();
        do_push(&a, MASTER, "pat", "me", &repo, &a_base, false).await.unwrap();
        do_pull(&b, MASTER, "pat", "me", &repo, &b_base, false).await.unwrap();
        assert!(db::list_vault_files(&b, &id).await.unwrap().is_empty());
        assert_eq!(db::list_vault_files(&a, &id).await.unwrap().len(), 2);
    }
}
