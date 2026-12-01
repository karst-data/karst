//! Pure-Rust Language Server Protocol (`karst-lsp`) for `.sql` models and macros.

pub mod analysis;
pub mod protocol;
pub mod server;

pub use server::LspServer;

/// Run the LSP server synchronously over process `stdin` and `stdout`.
pub fn run_stdio_server() -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut srv = LspServer::new();
    srv.run_stdio(&mut reader, &mut writer)
}
