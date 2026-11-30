//! `zal-lsp`: a Language Server for ZAL over stdio (JSON-RPC 2.0 with
//! `Content-Length` framing), fed by `zal-compiler`.
//!
//! Capabilities: diagnostics with codes, ranges and fix hints on open, change
//! and save; hover (signatures, effects, checkpoints, secrets, inferred local
//! types); go-to-definition, also through `import ... as alias`; completion
//! (keywords, effects, `alias.` members, enum variants, record fields,
//! builtins); formatting via `zal fmt`; code actions from compiler fix hints.

#![forbid(unsafe_code)]

pub mod fixes;
pub mod index;
pub mod rpc;
pub mod server;
pub mod text;

use std::io::{self, BufRead, Write};

/// Serve until `exit` or end of input. Returns the process exit code: 0 after
/// `shutdown` then `exit`, 1 otherwise (LSP 3.17 §exit).
pub fn serve(mut input: impl BufRead, output: impl Write) -> io::Result<i32> {
    let mut s = server::Server::new(output);
    loop {
        let Some(msg) = rpc::read_message(&mut input)? else { return Ok(1) };
        if let server::Flow::Exit(code) = s.handle(msg)? {
            return Ok(code);
        }
    }
}
