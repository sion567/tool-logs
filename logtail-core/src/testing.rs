//! 测试设施（§17）：in-process russh sshd 桩，验证"连接→exec→读行→EOF→Ended"全链路，
//! 不需要真实服务器。仅 feature "test-util" 下编译——core 集成测试与前端 e2e 测试共用。
//!
//! echo 桩：按 exec 的命令字决定载荷（模拟不同的远端输出形态）
//! - `echo`        → 两行（`echo hi; exit 0`）
//! - `crlf`        → CRLF 行尾（Windows 风格 / 某些 agent 输出）
//! - `big`         → 500 行、每包 25 行分 20 次发（高吞吐分包重组）
//! - `sudo -S …`   → 等 stdin 密码，比对 sudo_pw：对则发 "sudo-ok"，错则发拒绝信息（[v0.8.1]）
//! - `… \| grep …` → [v0.6] 模拟服务端 grep：只回传匹配行

use std::sync::Arc;
use std::time::Duration;

// [v0.11] russh 0.67：KeyPair 更名 PrivateKey；server Handler 为原生 AFIT trait
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Handler, Msg, Session};
use russh::{Channel, ChannelId};

use crate::config::server::AuthCfg;
use crate::ssh::{connect, LogStream, StreamEvent};

pub struct TestServer {
    /// sudo 密码握手用：Some(期望密码) 时启用 sudo 模拟
    sudo_pw: Option<String>,
    /// exec 收到 sudo -S 命令时记下 channel，等 data 回调收密码
    await_pw: Option<ChannelId>,
}

impl TestServer {
    pub fn new(sudo_pw: Option<String>) -> Self {
        Self {
            sudo_pw,
            await_pw: None,
        }
    }
}

impl Handler for TestServer {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    // [v0.11] russh 0.67：channel open 改为 reply 句柄显式 accept（丢弃 = 拒绝）
    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    // [v0.11 JumpProxy] direct-tcpip：接受并桥接到真实 TCP——模拟 sshd 的本地转发语义，
    // 供跳板链路集成测试（client connect_via → 本桩 → 目标桩）
    #[allow(clippy::too_many_arguments)]
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        let target = (host_to_connect.to_string(), port_to_connect);
        tokio::spawn(async move {
            // 目标不可达：静默退出（客户端表现为通道 EOF）
            let Ok(mut tcp) =
                tokio::net::TcpStream::connect((target.0.as_str(), target.1 as u16)).await
            else {
                return;
            };
            let mut ch = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut ch, &mut tcp).await;
        });
        Ok(())
    }

    // [v0.8.1] sudo -S 握手：stdin 数据 = 密码行，比对后回数据
    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let (Some(expected), Some(_)) = (&self.sudo_pw, self.await_pw) {
            let got = String::from_utf8_lossy(data).trim_end().to_string();
            let mut payload = "sudo: 密码错误
"
            .to_string();
            if got == *expected {
                payload = "sudo-ok
"
                .to_string();
            }
            // [v0.11] russh 0.67：Session::data/eof/close 返回 Result；桩内发送失败无从恢复，忽略
            let _ = session.data(channel, payload.into_bytes());
            let _ = session.eof(channel);
            let _ = session.close(channel);
            self.await_pw = None;
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).to_string();
        // [v0.8.1] sudo -S：等 stdin 密码（data 回调），本轮不发载荷
        if cmd.contains("sudo -S") {
            if self.sudo_pw.is_some() {
                self.await_pw = Some(channel);
            } else {
                // 未启用 sudo 模拟：模拟 NOPASSWD 缺失——直接回错误
                let _ = session.data(channel, b"sudo: a password is required\n".to_vec());
                let _ = session.eof(channel);
                let _ = session.close(channel);
            }
            return Ok(());
        }
        // [v0.8.1] sudo -n：模拟"未配 NOPASSWD"——报错进日志流（本桩语义固定）
        if cmd.contains("sudo -n") {
            let _ = session.data(channel, b"sudo: a password is required\n".to_vec());
            let _ = session.eof(channel);
            let _ = session.close(channel);
            return Ok(());
        }
        // [v0.6] 模拟服务端 grep：命令带 `| grep -E --line-buffered '<pat>'` 时，
        // 只回传匹配行（子串匹配模拟 ERE 的常用子集）
        let grep_pat = cmd.split("--line-buffered ").nth(1).map(|rest| {
            rest.trim_start()
                .trim_start_matches('\'')
                .split('\'')
                .next()
                .unwrap_or("")
                .to_string()
        });
        let payload: Vec<String> = if cmd.contains("docker logs") {
            // docker JSON 包壳载荷（--timestamps 前缀在 log 字段内，与真机一致）
            let p1 = r#"{"log":"2026-01-05T14:02:04.123+08:00 db error: connection refused\n","stream":"stderr","time":"2026-01-05T06:02:04.123Z"}"#;
            let p2 = r#"{"log":"plain info line\n","stream":"stdout","time":"2026-01-05T06:02:05.000Z"}"#;
            vec![p1.to_string(), p2.to_string()]
        } else {
            match cmd.trim() {
                "crlf" => vec!["hi".into(), "second line".into()],
                "big" => (0..500usize)
                    .map(|no| format!("big-{no:04}-{}", "x".repeat(30)))
                    .collect(),
                _ => vec!["hi".into(), "second line".into()],
            }
        };
        let payload: Vec<String> = match &grep_pat {
            Some(pat) if !pat.is_empty() => payload
                .into_iter()
                .filter(|l| l.contains(pat.as_str()))
                .collect(),
            _ => payload,
        };
        if cmd.contains("big") {
            // 500 行分 20 包发（高吞吐路径）
            for chunk in payload.chunks(25) {
                let buf = format!("{}\n", chunk.join("\n"));
                let _ = session.data(channel, buf.into_bytes());
            }
        } else if !payload.is_empty() {
            let buf = format!("{}\n", payload.join("\n"));
            let _ = session.data(channel, buf.into_bytes());
        }
        let _ = session.eof(channel);
        let _ = session.close(channel);
        Ok(())
    }
}

pub async fn spawn_sshd() -> anyhow::Result<u16> {
    spawn_sshd_sudo(None).await
}

pub async fn spawn_sshd_sudo(sudo_pw: Option<String>) -> anyhow::Result<u16> {
    // [v0.11] russh 0.67：KeyPair::generate_ed25519 → PrivateKey::random（rand 0.10）
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("生成 host key");
    // [v0.11] russh 0.67：server::Config 标记 #[non_exhaustive]，外部不能再走结构体字面量
    //（连 ..Default::default() 都不行），改为 default 后改字段
    let mut config = russh::server::Config::default();
    config.keys = vec![host_key];
    let config = Arc::new(config);

    // 必须用 tokio listener：std 的阻塞 accept 会堵死 runtime worker，
    // run_stream 任务被饿死 → 客户端永远等不到 server SSH ID
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();

    tokio::spawn(async move {
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(x) => x,
                Err(_) => break,
            };
            let config = config.clone();
            let server = TestServer::new(sudo_pw.clone());
            tokio::spawn(async move {
                let _ = russh::server::run_stream(config, socket, server).await;
            });
        }
    });
    Ok(port)
}

/// 连上并 exec 给定命令，返回 LogStream（带 15s 握手超时兜底）
pub async fn open_stream(port: u16, cmd: &str) -> anyhow::Result<LogStream> {
    let auth = AuthCfg::Password {
        password: "pw".into(),
    };
    let connect_fut = connect("127.0.0.1", port, "tester", &auth);
    let sess = match tokio::time::timeout(Duration::from_secs(15), connect_fut).await {
        Ok(r) => r?,
        Err(_) => anyhow::bail!("connect 15s 超时——握手卡死"),
    };
    let ch = sess.channel_open_session().await?;
    ch.exec(true, cmd.as_bytes()).await?;
    Ok(LogStream::new(ch))
}

/// 读到 Ended 为止收集全部行（上限轮次防死循环）
pub async fn collect_until_ended(mut log: LogStream) -> anyhow::Result<(Vec<String>, bool)> {
    let mut got = Vec::new();
    let mut ended = false;
    for _ in 0..2000 {
        match log.try_next().await? {
            Some(StreamEvent::Lines(lines)) => got.extend(lines),
            Some(StreamEvent::Ended) => {
                ended = true;
                break;
            }
            None => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    log.teardown().await;
    Ok((got, ended))
}
