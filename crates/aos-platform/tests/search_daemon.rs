//! Run the actual async daemon against an isolated loopback SearXNG response.
use aos_ipc::BusClient;
use aos_proto::{WebSearchRequest, WebSearchResponse};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[tokio::test]
async fn search_daemon_can_use_blocking_http_from_an_async_service() {
    let bus_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = bus_listener.local_addr().unwrap().to_string();
    let broker = tokio::spawn(aos_ipc::broker::serve(bus_listener));
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", http.local_addr().unwrap());
    let endpoint = tokio::spawn(async move {
        let (socket, _) = http.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut request = String::new();
        reader.read_line(&mut request).await.unwrap();
        assert!(request.starts_with("GET /search?q=WebAssembly&format=json"));
        let mut header = String::new();
        while reader.read_line(&mut header).await.unwrap() > 0 && header != "\r\n" {
            header.clear();
        }
        let body = r#"{"results":[{"title":"Local result","url":"https://example.test/wasm","content":"Isolation"}]}"#;
        let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
    });
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let home = std::env::temp_dir().join(format!("aos-search-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir_all(home.join("var/run")).unwrap();
    std::fs::write(
        home.join("var/run/preferences.json"),
        serde_json::json!({"searxng_url":url}).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join("platform.yaml"),
        serde_json::json!({"bus":addr,"net_mode":"online"}).to_string(),
    )
    .unwrap();
    let mut daemon = tokio::process::Command::new(env!("CARGO_BIN_EXE_aos-platformd"))
        .current_dir(&home)
        .env("AOS_HOME", &home)
        .arg("platform.yaml")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let bus = BusClient::connect(&addr, "test-ui").await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        while !bus.lookup("web.search").await.unwrap() {
            assert!(daemon.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let req = WebSearchRequest {
            query: "WebAssembly".into(),
            max_results: 1,
            actor: "agent:test".into(),
            caps: vec![],
            engine: "searxng".into(),
        };
        bus.call::<_, WebSearchResponse>("web.search", &req, vec![])
            .await
    })
    .await;
    daemon.kill().await.unwrap();
    broker.abort();
    assert_eq!(
        home.canonicalize().unwrap().parent().unwrap(),
        std::env::temp_dir().canonicalize().unwrap()
    );
    std::fs::remove_dir_all(&home).unwrap();
    let result = result.unwrap().unwrap();
    endpoint.await.unwrap();
    assert_eq!(result.results.len(), 1);
    assert_eq!(result.results[0].url, "https://example.test/wasm");
}
