//! 连接与认证（§7.1）

use std::sync::{Arc, Mutex};

use anyhow::Result;
use russh::client::{self, Handle};
use russh::keys::PublicKeyOrCertificate;

use crate::config::server::{AuthCfg, JumpTarget};
use crate::error::LogtailError;

/// [v0.10 §16.5] 主机密钥 TOFU：check_server_key 只记录指纹，
/// 接受/拒绝的判定在 connect_with 里与 known_hosts 比对后统一处理。
/// [v0.11] russh 0.67：参数改为 PublicKeyOrCertificate——证书形态的主机密钥
/// 不在我们 TOFU 范围（found 留空 → 上层报"未能取得主机密钥指纹"），只记普通公钥
#[derive(Debug)]
pub struct ClientHandler {
    pub found: Arc<Mutex<Option<String>>>,
}

// [v0.11] russh 0.67 起 Handler 是原生 async fn in trait（AFIT），不再需要 async-trait 宏
impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        if let PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key {
            *self.found.lock().unwrap() =
                Some(key.fingerprint(russh::keys::HashAlg::Sha256).to_string());
        }
        Ok(true) // 判定延后：connect_with 比对 known_hosts
    }
}

/// 建立连接并完成认证（TOFU 主机密钥，known_hosts 用默认路径）
pub async fn connect(
    host: &str,
    port: u16,
    user: &str,
    auth: &AuthCfg,
) -> Result<Handle<ClientHandler>> {
    connect_with(host, port, user, auth, &known_hosts_path()).await
}

/// [v0.10 §16.5] TOFU 已知主机文件路径
pub fn known_hosts_path() -> std::path::PathBuf {
    crate::config::config_dir().join("known_hosts")
}

/// 已知主机条目：`host:port fingerprint`
fn read_known_host(path: &std::path::Path, ident: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()?.lines().find_map(|l| {
        let (id, fp) = l.split_once(' ')?;
        (id == ident).then(|| fp.to_string())
    })
}

fn append_known_host(path: &std::path::Path, ident: &str, fp: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{ident} {fp}")?;
    Ok(())
}

/// 建立连接并完成认证 + [v0.10 §16.5] 主机密钥 TOFU 指纹固定：
/// - 首次连接（known_hosts 无条目）：记录指纹并继续
/// - 已有条目且指纹一致：继续
/// - 已有条目且指纹不一致：**拒绝连接**（疑似 MITM），报错指明处理办法
pub async fn connect_with(
    host: &str,
    port: u16,
    user: &str,
    auth: &AuthCfg,
    known_hosts: &std::path::Path,
) -> Result<Handle<ClientHandler>> {
    let ident = format!("{host}:{port}");
    let expected = read_known_host(known_hosts, &ident);
    let found = Arc::new(Mutex::new(None::<String>));

    let config = Arc::new(client::Config::default());
    let handle = client::connect(
        config,
        (host, port),
        ClientHandler {
            found: found.clone(),
        },
    )
    .await
    .map_err(|e| LogtailError::SshConnect(format!("{host}:{port}: {e}")))?;

    tofu_and_auth(
        handle,
        host,
        &ident,
        user,
        auth,
        expected,
        found,
        known_hosts,
    )
    .await
}

/// [v0.11 JumpProxy] 经跳板连接（默认 known_hosts 路径）：
/// 先认证跳板（TOFU 同样生效），再在其上开 direct-tcpip 隧道到目标，
/// 目标 SSH 握手跑在隧道流上（connect_stream）——目标侧 TOFU/认证与直连完全一致。
/// 返回 (跳板句柄, 目标句柄)：**跳板句柄必须保活**（丢进 ActiveSession），
/// 丢弃即断 TCP → 隧道随之断开。
pub async fn connect_via(
    jump: &JumpTarget,
    host: &str,
    port: u16,
    user: &str,
    auth: &AuthCfg,
) -> Result<(Handle<ClientHandler>, Handle<ClientHandler>)> {
    connect_via_with(jump, host, port, user, auth, &known_hosts_path()).await
}

/// connect_via 的 known_hosts 可注入版本（集成测试用）
pub async fn connect_via_with(
    jump: &JumpTarget,
    host: &str,
    port: u16,
    user: &str,
    auth: &AuthCfg,
    known_hosts: &std::path::Path,
) -> Result<(Handle<ClientHandler>, Handle<ClientHandler>)> {
    let jump_handle = connect_with(&jump.host, jump.port, &jump.user, &jump.auth, known_hosts)
        .await
        .map_err(|e| {
            LogtailError::SshConnect(format!(
                "跳板 {}@{}:{}: {e}",
                jump.user, jump.host, jump.port
            ))
        })?;
    let channel = jump_handle
        .channel_open_direct_tcpip(host, port as u32, "127.0.0.1", 0)
        .await
        .map_err(|e| {
            LogtailError::SshConnect(format!(
                "经跳板 {}:{} 打开到 {host}:{port} 的隧道失败: {e}",
                jump.host, jump.port
            ))
        })?;
    // 隧道流：russh 直接以它为底层跑目标 SSH 协议，无需本地端口监听
    let stream = channel.into_stream();

    let ident = format!("{host}:{port}");
    let expected = read_known_host(known_hosts, &ident);
    let found = Arc::new(Mutex::new(None::<String>));
    let config = Arc::new(client::Config::default());
    let handle = client::connect_stream(
        config,
        stream,
        ClientHandler {
            found: found.clone(),
        },
    )
    .await
    .map_err(|e| LogtailError::SshConnect(format!("{host}:{port}（经跳板）: {e}")))?;
    // TOFU/认证错误原样上抛（指纹不匹配等语义不因跳板而变，避免误标成"认证失败"）
    let handle = tofu_and_auth(
        handle,
        host,
        &ident,
        user,
        auth,
        expected,
        found,
        known_hosts,
    )
    .await?;
    Ok((jump_handle, handle))
}

/// TOFU 比对 + 认证（[v0.11] 从 connect_with 拆出的后半段，
/// 供直连 connect_with 与跳板 connect_via 共用）
#[allow(clippy::too_many_arguments)]
async fn tofu_and_auth(
    mut handle: Handle<ClientHandler>,
    host: &str,
    ident: &str,
    user: &str,
    auth: &AuthCfg,
    expected: Option<String>,
    found: Arc<Mutex<Option<String>>>,
    known_hosts: &std::path::Path,
) -> Result<Handle<ClientHandler>> {
    let fp = found
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| LogtailError::SshConnect("未能取得主机密钥指纹".into()))?;
    match &expected {
        Some(e) if *e != fp => {
            return Err(LogtailError::SshConnect(format!(
                "主机密钥指纹不匹配（{ident}）：记录={e}，本次={fp}。若确认服务器重装/换钥，删除 known_hosts 中该行后重试"
            ))
            .into());
        }
        Some(_) => {}
        None => append_known_host(known_hosts, ident, &fp)?, // TOFU 首连记录
    }
    let ok = match auth {
        AuthCfg::Password { password } => handle
            .authenticate_password(user, password.as_str())
            .await
            .map_err(|e| LogtailError::AuthFailed(format!("{user}@{host}: {e}")))?,
        AuthCfg::Key { path, passphrase } => {
            let key = russh::keys::load_secret_key(expand_home(path), passphrase.as_deref())
                .map_err(|e| LogtailError::AuthFailed(format!("加载私钥 {path} 失败: {e}")))?;
            // [v0.11] russh 0.67：私钥需包 PrivateKeyWithHashAlg；RSA 哈希协商取服务器最优
            let hash = handle
                .best_supported_rsa_hash()
                .await
                .map_err(|e| LogtailError::AuthFailed(format!("{user}@{host}: {e}")))?
                .flatten();
            let key = russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash);
            handle
                .authenticate_publickey(user, key)
                .await
                .map_err(|e| LogtailError::AuthFailed(format!("{user}@{host}: {e}")))?
        }
        // [v0.10.9] Keyring 认证应在连接前经 ServerConfig::resolved_auth 解析成
        // Password——直连到此属调用方遗漏，给明确报错而不是吞掉
        AuthCfg::Keyring { .. } => {
            return Err(LogtailError::AuthFailed(format!(
                "{user}@{host}: Keyring 认证未解析（应先调 ServerConfig::resolved_auth）"
            ))
            .into())
        }
    };
    // [v0.11] russh 0.67：认证结果从 bool 改为 AuthResult 枚举
    if !ok.success() {
        return Err(LogtailError::AuthFailed(format!("{user}@{host} 认证被拒绝")).into());
    }
    Ok(handle)
}

/// [§16.4] 只认 ~/ 前缀；HOME 缺失则原样返回，让连接阶段暴露明确错误
fn expand_home(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            return format!("{}/{}", home.trim_end_matches('/'), rest);
        }
    }
    p.to_string()
}
