# Makes callwake write down what it says to servers and hears from them (only for looking into a failure)
p='src/lsp/client.rs'; t=open(p,encoding='utf8',newline='').read(); nl="\r\n" if "\r\n" in t else "\n"; t=t.replace("\r\n","\n")
a='''    let has_method = msg.get("method").and_then(Value::as_str);
    let has_id = msg.get("id");
'''
assert t.count(a)==1; t=t.replace(a,'    wire("<-", &msg);\n'+a)
a='            let write = write_lsp_frame(&mut stdin, &frame.payload);\n'
assert t.count(a)==1; t=t.replace(a,'            if let Ok(msg) = serde_json::from_slice(&frame.payload) {\n                wire("->", &msg);\n            }\n'+a)
t+='''
fn wire(way: &str, msg: &Value) {
    use std::io::Write;
    let path = std::env::temp_dir().join("callwake-wire.txt");
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_millis());
    let method = msg["method"].as_str().unwrap_or("answer");
    let params = &msg["params"];
    let text = if method.ends_with("publishDiagnostics") {
        let all = params["diagnostics"].as_array().map_or(0, Vec::len);
        format!("{} {all} {} {}", params["uri"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default(), params["version"], params["diagnostics"][0]["message"])
    } else if method.starts_with("textDocument/did") {
        format!("{} {}", params["textDocument"]["uri"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default(), params["textDocument"]["version"])
    } else if method.ends_with("didChangeWatchedFiles") {
        let all = params["changes"].as_array().map_or(0, Vec::len);
        format!("{all} {}", params["changes"][0])
    } else {
        format!("{}{}{}", params, msg["result"], msg["error"])
    };
    let text: String = text.replace(['\\n', '\\r'], " ").chars().take(260).collect();
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(format!("{at} {way} {method} {} {text}\\n", msg["id"]).as_bytes());
    }
}
'''
open(p,'w',encoding='utf8',newline='').write(t.replace("\n",nl))
