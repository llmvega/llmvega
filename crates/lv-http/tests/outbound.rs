//! The provider client's guards, against a small server on the loopback address.

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// A server on the loopback address that answers `/start` with a redirect to `location` (in
/// which `{base}` is its own address) and anything else with 200.
async fn start(location: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let location = location.replace("{base}", &base);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let location = location.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let reply = if request.starts_with("GET /start ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok".to_string()
                };
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    base
}

#[tokio::test]
async fn redirects_are_followed_only_on_the_same_host() {
    let client = lv_http::build_client().unwrap();

    let same = start("{base}/next").await;
    let r = client.get(format!("{same}/start")).send().await.unwrap();
    assert_eq!(r.status(), 200);

    // To another host (here `localhost` rather than the address): not followed.
    let other = start("http://localhost:9/next").await;
    let r = client.get(format!("{other}/start")).send().await.unwrap();
    assert_eq!(r.status(), 302);

    // To the metadata service: not followed.
    let metadata = start("http://169.254.169.254/latest/meta-data/").await;
    let r = client.get(format!("{metadata}/start")).send().await.unwrap();
    assert_eq!(r.status(), 302);
}

#[tokio::test]
async fn a_name_that_leads_to_the_metadata_service_is_not_connected_to() {
    let client = lv_http::build_client().unwrap();
    // reqwest resolves a host given as text through the resolver only when it is a name; an
    // address written as a name in a URL is parsed as an address, so the resolver is asked
    // directly here, and the text check covers addresses (see `safe_url`).
    let refused = lv_http::outbound::resolve_guarded("169.254.169.254", None).await.unwrap_err();
    assert!(refused.to_string().contains("metadata service"));
    // A name the loopback answers for is fine.
    let base = start("{base}/next").await.replace("127.0.0.1", "localhost");
    assert_eq!(client.get(format!("{base}/next")).send().await.unwrap().status(), 200);
}
