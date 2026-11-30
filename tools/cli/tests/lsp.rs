//! `zal lsp` speaks LSP on stdio (the server itself is tested in tools/lsp).

use std::io::{Read, Write};
use std::process::{Command, Stdio};

fn frame(body: &str) -> String {
    format!("Content-Length: {}\r\n\r\n{body}", body.len())
}

#[test]
fn zal_lsp_initialize_shutdown_exit() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_zal")).arg("lsp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = [
        frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#),
        frame(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#),
        frame(r#"{"jsonrpc":"2.0","id":2,"method":"shutdown"}"#),
        frame(r#"{"jsonrpc":"2.0","method":"exit"}"#),
    ]
    .concat();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    assert!(child.wait().unwrap().success(), "exit code 0 after shutdown");
    assert!(out.contains(r#""serverInfo":{"name":"zal-lsp""#), "{out}");
    assert!(out.contains(r#""id":2,"jsonrpc":"2.0","result":null"#) || out.contains(r#""result":null"#), "{out}");
}
