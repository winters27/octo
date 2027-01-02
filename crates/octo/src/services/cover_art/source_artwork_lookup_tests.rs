use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use octo_core::soulseek::soulseek_metadata_service::RoutingKind;

fn routing(url: Option<&str>) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Artist".into()),
        title: Some("Title".into()),
        artwork_url: url.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn artwork_urls_are_absolute_http_or_https_without_user_info() {
    assert!(valid_artwork_url("https://i1.sndcdn.com/art.jpg"));
    assert!(valid_artwork_url("http://f4.bcbits.com/img/a_10.jpg"));
    assert!(!valid_artwork_url(""));
    assert!(!valid_artwork_url("not a url"));
    assert!(!valid_artwork_url("ftp://example.com/a.jpg"));
    assert!(!valid_artwork_url("https://user:pass@example.com/a.jpg"));
    assert!(!valid_artwork_url("https:///no-host"));
    assert!(!valid_artwork_url(&format!(
        "https://example.com/{}",
        "a".repeat(2048)
    )));
    assert!(!valid_artwork_url(" https://example.com/a.jpg"));
}

#[tokio::test]
async fn serves_image_bytes_from_the_routing_url() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/cover.jpg"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/jpeg")
                .set_body_bytes(b"jpeg-bytes".to_vec()),
        )
        .mount(&server)
        .await;

    let source = SourceArtworkLookup::new();
    let bytes = source
        .try_fetch(&routing(Some(&format!("{}/cover.jpg", server.uri()))), false)
        .await;
    assert_eq!(bytes.as_deref(), Some(&b"jpeg-bytes"[..]));
}

#[tokio::test]
async fn misses_on_failure_non_image_missing_url_and_oversized_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/missing.jpg"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/html")
                .set_body_string("<html></html>"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/big.jpg"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/jpeg")
                .set_body_bytes(vec![1u8; 11]),
        )
        .mount(&server)
        .await;

    let source = SourceArtworkLookup::with_limit(10);
    assert_eq!(source.try_fetch(&routing(None), false).await, None);
    assert_eq!(source.try_fetch(&routing(Some("not a url")), false).await, None);
    assert_eq!(
        source
            .try_fetch(&routing(Some(&format!("{}/missing.jpg", server.uri()))), true)
            .await,
        None
    );
    assert_eq!(
        source
            .try_fetch(&routing(Some(&format!("{}/page", server.uri()))), false)
            .await,
        None
    );
    assert_eq!(
        source
            .try_fetch(&routing(Some(&format!("{}/big.jpg", server.uri()))), false)
            .await,
        None
    );
}
