#[test]
fn integration_round_trip_uses_private_per_test_state() {
    let sock = std::env::var("ANNEAL_SERVICE_KV_SOCK").expect("ANNEAL_SERVICE_KV_SOCK");
    assert_eq!(
        kv_client::request(&sock, "GET", "/kv/welcome", ""),
        (200, "hello-from-fixture".to_owned())
    );
    assert_eq!(kv_client::request(&sock, "GET", "/kv/ephemeral", "").0, 404);
    assert_eq!(
        kv_client::request(&sock, "POST", "/kv/ephemeral", "rust-value"),
        (200, "stored".to_owned())
    );
    assert_eq!(
        kv_client::request(&sock, "GET", "/kv/ephemeral", ""),
        (200, "rust-value".to_owned())
    );
}
