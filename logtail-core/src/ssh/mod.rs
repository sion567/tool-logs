//! SSH 模块（§7）：连接认证 / 命令流 / 会话泵

pub mod client;
pub mod session;
pub mod stream;

pub use client::{connect, connect_via, ClientHandler};
// [v0.11] russh 升 0.67.1 后 russh 依赖收敛到 core（TUI 只用 Disconnect，经此重导出取用），
// russh 的 features（ring 后端等）只在 core 声明一处
pub use russh::Disconnect;
pub use session::ActiveSession;
pub use stream::{LineBuffer, LogStream, StreamEvent};
