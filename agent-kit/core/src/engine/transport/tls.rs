//! 基座 TLS：设置 `AGENT_KIT_TLS_CERT` / `AGENT_KIT_TLS_KEY`（PEM 路径）后，
//! 管线监听升级为 TLS——控制连接与插件连接共用同一监听，接受后即进入既有帧协议。
//! SDK 侧（Java/Python/TS）用语言原生 TLS 客户端连接（自签名时提供 insecure 选项）。
//!
//! 认证增强：`AGENT_KIT_TOKENS`（逗号分隔多令牌）——任意一个令牌即可通过认证，
//! 兼容 `AGENT_KIT_TOKEN`（单令牌）。多租户数据隔离仍是路线图。

use std::path::PathBuf;
use std::sync::Arc;

use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};

/// TLS 服务端配置（证书 + 私钥 PEM 路径）。
#[derive(Clone, Debug)]
pub struct TlsConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
}

impl TlsConfig {
    /// 从环境变量解析：两个变量都设置才启用 TLS。
    pub fn from_env() -> Option<Self> {
        let cert = std::env::var("AGENT_KIT_TLS_CERT").ok()?;
        let key = std::env::var("AGENT_KIT_TLS_KEY").ok()?;
        if cert.trim().is_empty() || key.trim().is_empty() {
            return None;
        }
        Some(TlsConfig { cert_path: PathBuf::from(cert), key_path: PathBuf::from(key) })
    }

    fn load(&self) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> {
        // rustls-pemfile 已停止维护（RUSTSEC-2025-0134）；改用 rustls 官方
        // pki-types 的 PemObject 解析（同一 PEM 语义，零额外依赖）。
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&self.cert_path)
            .map_err(|e| format!("cannot read TLS cert {}: {e}", self.cert_path.display()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| format!("invalid TLS cert PEM: {e}"))?;
        if certs.is_empty() {
            return Err("TLS cert PEM contains no certificate".to_string());
        }
        let key = PrivateKeyDer::from_pem_file(&self.key_path)
            .map_err(|e| format!("cannot read/invalid TLS key {}: {e}", self.key_path.display()))?;
        Ok((certs, key))
    }

    /// 构建服务端 acceptor（兼容现代 TLS 客户端）。返回 Arc 供多连接共享。
    pub fn server_acceptor(&self) -> Result<Arc<rustls::ServerConfig>, String> {
        let (certs, key) = self.load()?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| format!("TLS server config: {e}"))
            .map(Arc::new)
    }
}

/// 用 TLS 配置包裹已 accept 的 TCP 流（服务端握手）。
pub fn wrap_server(
    cfg: &Arc<rustls::ServerConfig>,
    stream: std::net::TcpStream,
) -> Result<rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>, String> {
    let conn = rustls::ServerConnection::new(cfg.clone())
        .map_err(|e| format!("TLS server handshake setup: {e}"))?;
    Ok(rustls::StreamOwned::new(conn, stream))
}

/// 认证：令牌集合校验。`AGENT_KIT_TOKEN`（单令牌）与 `AGENT_KIT_TOKENS`（逗号分隔）任一命中即可。
pub fn accepted_tokens() -> Option<Vec<String>> {
    let multi = std::env::var("AGENT_KIT_TOKENS").ok();
    if let Some(list) = multi {
        let tokens: Vec<String> = list
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(String::from)
            .collect();
        if !tokens.is_empty() {
            return Some(tokens);
        }
    }
    std::env::var("AGENT_KIT_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .map(|t| vec![t])
}

/// 常量时间字节比较（借助 HMAC-SHA256 + `ring::hmac::verify` 消除长度与逐字节时序泄漏）。
fn constant_time_eq(expected: &[u8], presented: &[u8]) -> bool {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"agent-kit-token-verify");
    let tag = ring::hmac::sign(&key, expected);
    ring::hmac::verify(&key, presented, tag.as_ref()).is_ok()
}

/// 令牌校验（常量时间比较，避免时序侧信道）：accepted 为 None 表示不启用认证。
pub fn token_ok(accepted: &Option<Vec<String>>, presented: Option<&str>) -> bool {
    match accepted {
        None => true,
        Some(list) => match presented {
            None => false,
            Some(p) => {
                let pb = p.as_bytes();
                // 遍历全部候选令牌，避免短路泄漏命中的索引位置。
                let mut matched = false;
                for t in list {
                    if constant_time_eq(t.as_bytes(), pb) {
                        matched = true;
                    }
                }
                matched
            }
        },
    }
}

/// 从环境变量装载 TLS acceptor（serve_base 用）：
/// - 未配置（`AGENT_KIT_TLS_CERT`/`KEY` 缺任一或为空）→ `Ok(None)`，明文监听；
/// - 配置了但无效（路径不可读 / PEM 解析失败）→ `Err`——**fail-closed**，基座启动失败。
///   静默回落明文会让"以为加密了"的部署裸奔，所以配置存在即必须成功。
pub fn acceptor_from_env() -> std::result::Result<Option<Arc<rustls::ServerConfig>>, String> {
    match TlsConfig::from_env() {
        None => Ok(None),
        Some(cfg) => cfg.server_acceptor().map(Some),
    }
}



/// 测试/嵌入用的组合读写 trait（trait object 需要）。
pub trait ReadWrite: std::io::Read + std::io::Write {}
impl<T: std::io::Read + std::io::Write> ReadWrite for T {}

/// 拆分后的独立读端/写端。
pub type SplitIo = (Box<dyn std::io::Read + Send>, Box<dyn std::io::Write + Send>);

/// 连接抽象：普通 TCP 或 TLS 包装——上层协议（帧读写）统一经由 `Conn`。
pub enum Conn {
    Plain(std::net::TcpStream),
    /// 任意读写流（TLS 客户端流/测试桩）。
    Boxed(Box<dyn ReadWrite + Send>),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>>),
}

impl Conn {
    pub fn get_ref(&self) -> Option<&std::net::TcpStream> {
        match self {
            Conn::Plain(s) => Some(s),
            Conn::Boxed(_) => None,
            Conn::Tls(s) => Some(s.get_ref()),
        }
    }

    /// socket 层选项（TCP_NODELAY / SO_RCVTIMEO）——对两种流都作用于底层 socket。
    pub fn set_socket_options(&self, read_timeout: Option<std::time::Duration>) {
        if let Some(sock) = self.get_ref() {
            let _ = sock.set_nodelay(true);
            let _ = sock.set_read_timeout(read_timeout);
        }
    }

    /// 拆出独立读端/写端：普通 TCP 克隆 socket；TLS 启动拆分 I/O driver；
    /// 无法拆分（Boxed/非 Unix TLS）时把原 `Conn` 原样返回，由调用方退回串行。
    pub fn split_io(self) -> std::result::Result<SplitIo, Conn> {
        match self {
            Conn::Plain(s) => match s.try_clone() {
                Ok(reader) => Ok((Box::new(reader), Box::new(s))),
                Err(_) => Err(Conn::Plain(s)),
            },
            #[cfg(unix)]
            Conn::Tls(boxed) => match crate::engine::transport::tls_split::split_owned(*boxed) {
                Ok((writer, reader)) => Ok((Box::new(reader), Box::new(writer))),
                Err(owned) => Err(Conn::Tls(owned)),
            },
            other => Err(other),
        }
    }
}

impl std::io::Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Boxed(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        }
    }
}

impl std::io::Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Boxed(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Boxed(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// env 变量是进程级的：整个断言序列放在一个测试里顺序执行，结束时清理。
    #[test]
    fn acceptor_from_env_is_fail_closed() {
        // 未配置 → 明文监听（None）
        std::env::remove_var("AGENT_KIT_TLS_CERT");
        std::env::remove_var("AGENT_KIT_TLS_KEY");
        assert!(acceptor_from_env().unwrap().is_none());

        // 只配置一半 → 仍未启用
        std::env::set_var("AGENT_KIT_TLS_CERT", "/tmp/akit-nonexistent-cert.pem");
        std::env::remove_var("AGENT_KIT_TLS_KEY");
        assert!(acceptor_from_env().unwrap().is_none());

        // 配置了但无效（文件不存在）→ Err——fail-closed，绝不静默回落明文
        std::env::set_var("AGENT_KIT_TLS_KEY", "/tmp/akit-nonexistent-key.pem");
        let err = acceptor_from_env().unwrap_err();
        assert!(err.contains("cannot read TLS"), "{err}");

        std::env::remove_var("AGENT_KIT_TLS_CERT");
        std::env::remove_var("AGENT_KIT_TLS_KEY");
    }

    #[test]
    fn token_ok_constant_time_accepts_any_configured_token() {
        assert!(token_ok(&None, None));
        let tokens = Some(vec!["alpha-secret".to_string(), "beta-secret".to_string()]);
        assert!(token_ok(&tokens, Some("alpha-secret")));
        assert!(token_ok(&tokens, Some("beta-secret")));
        assert!(!token_ok(&tokens, Some("alpha-secre")));
        assert!(!token_ok(&tokens, Some("wrong")));
        assert!(!token_ok(&tokens, None));
    }
}
