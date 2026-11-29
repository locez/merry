use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

pub struct MockChatServer {
    addr: SocketAddr,
    captured_requests: Arc<Mutex<Vec<(String, String)>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockChatServer {
    pub fn start<F>(responder: F) -> Self
    where
        F: Fn(usize, &str) -> String + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local mock provider");
        let addr = listener.local_addr().expect("local addr");
        let captured_requests: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_for_server = Arc::clone(&captured_requests);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_for_server = Arc::clone(&shutdown);

        let handle = std::thread::spawn(move || {
            let mut request_index = 0usize;
            while !shutdown_for_server.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if shutdown_for_server.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut headers = String::new();
                let mut content_length: usize = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some((name, val)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = val.trim().parse().unwrap_or(0);
                    }
                    headers.push_str(&line);
                }
                if headers.is_empty() {
                    continue;
                }
                let mut body_bytes = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body_bytes);
                }
                let body = String::from_utf8_lossy(&body_bytes).into_owned();
                let sse_body = responder(request_index, &body);
                request_index += 1;
                captured_for_server
                    .lock()
                    .expect("lock")
                    .push((headers, body));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse_body.len(),
                    sse_body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            addr,
            captured_requests,
            shutdown,
            handle: Some(handle),
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    pub fn finish(mut self) -> Vec<(String, String)> {
        self.stop_server();
        self.captured_requests.lock().expect("lock").clone()
    }

    fn stop_server(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MockChatServer {
    fn drop(&mut self) {
        self.stop_server();
    }
}

pub fn sse_tool_call(call_id: &str, tool_name: &str, args: serde_json::Value) -> String {
    let chunk1 = serde_json::json!({
        "id": format!("chatcmpl-{call_id}"),
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": tool_name,
                        "arguments": args.to_string()
                    }
                }]
            },
            "finish_reason": null
        }]
    });
    let chunk2 = serde_json::json!({
        "id": format!("chatcmpl-{call_id}"),
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
        "usage": { "prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20 }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
}

pub fn sse_text_stop(index: usize, text: &str) -> String {
    let chunk1 = serde_json::json!({
        "id": format!("chatcmpl-{index}"),
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": null
        }]
    });
    let chunk2 = serde_json::json!({
        "id": format!("chatcmpl-{index}"),
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 15, "completion_tokens": 5, "total_tokens": 20 }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
}
