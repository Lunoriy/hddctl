use anyhow::{Context, Result, ensure};
use std::io::Write;
use std::process::{Command, Stdio};

pub fn post(topic: &str, message: &str) -> Result<()> {
    ensure!(
        (topic.starts_with("https://") || topic.starts_with("http://"))
            && !topic.chars().any(|c| c.is_control() || c.is_whitespace()),
        "ntfy_topic must be an HTTP or HTTPS URL"
    );
    ensure!(
        !message.starts_with('@') && !message.contains('\0'),
        "invalid ntfy message"
    );
    let mut curl = Command::new("curl")
        .args([
            "--disable",
            "--fail",
            "--silent",
            "--max-time",
            "10",
            "--noproxy",
            "localhost,127.0.0.1,::1",
            "--proto",
            "=http,https",
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}",
            "--header",
            "Content-Type: text/plain; charset=utf-8",
            "--request",
            "POST",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start curl for ntfy")?;
    // Send the topic through stdin so a private URL does not appear in the command line.
    let request = format!(
        "url = {}\ndata-binary = {}\n",
        curl_string(topic),
        curl_string(message)
    );
    let sent = curl
        .stdin
        .take()
        .context("open ntfy request body")?
        .write_all(request.as_bytes());
    let output = curl.wait_with_output()?;
    sent.context("write ntfy request body")?;
    let code: u16 = std::str::from_utf8(&output.stdout)
        .unwrap_or("")
        .parse()
        .unwrap_or(0);
    ensure!(
        output.status.success() && (200..300).contains(&code),
        "ntfy POST failed (HTTP {code})"
    );
    Ok(())
}

fn curl_string(value: &str) -> String {
    let escaped = value
        .replace('\\', r"\\")
        .replace('"', r#"\""#)
        .replace('\n', r"\n")
        .replace('\r', r"\r")
        .replace('\t', r"\t");
    format!("\"{escaped}\"")
}

#[cfg(test)]
pub fn fake_server(code: u16) -> (String, std::thread::JoinHandle<String>) {
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hddctl-test", server.local_addr().unwrap());
    let receive = std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        assert!(request.starts_with("POST /hddctl-test "));
        let mut length = None;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header.trim().is_empty() {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).unwrap();
        write!(
            stream,
            "HTTP/1.1 {code} Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        String::from_utf8(body).unwrap()
    });
    (url, receive)
}
