//! `zal-lsp`: stdio language server (also available as `zal lsp`).

#![forbid(unsafe_code)]

fn main() {
    let stdin = std::io::stdin();
    let code = match zal_lsp::serve(stdin.lock(), std::io::stdout().lock()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("zal-lsp: {e}");
            1
        }
    };
    std::process::exit(code);
}
