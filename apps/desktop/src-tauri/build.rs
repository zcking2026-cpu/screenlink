use std::fs;
use std::path::Path;

fn main() {
    let dist_dir = Path::new("../dist");
    let index_html = dist_dir.join("index.html");
    if !index_html.exists() {
        if let Err(err) = fs::create_dir_all(dist_dir) {
            panic!("failed to create fallback dist directory: {err}");
        }
        let placeholder = "<!doctype html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\" /><title>ScreenLink</title></head>\n<body><div id=\"root\"></div></body>\n</html>\n";
        if let Err(err) = fs::write(&index_html, placeholder) {
            panic!("failed to write fallback dist/index.html: {err}");
        }
    }

    println!("cargo:rerun-if-changed=../dist/index.html");
    tauri_build::build();
}
