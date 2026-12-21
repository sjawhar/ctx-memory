use super::*;

#[test]
fn authorization_uses_only_identity_scopes_and_s256() -> Result<()> {
    let client = DesktopClient {
        client_id: "1234567890-fixture.apps.googleusercontent.com".to_owned(),
        client_secret: "only-for-token-exchange".to_owned(),
    };
    let redirect = Url::parse("http://127.0.0.1:47113/")?;
    let request = authorize_url(
        &client,
        &redirect,
        "state-for-this-request",
        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
    )?;
    let fields: std::collections::HashMap<_, _> = request.query_pairs().collect();
    assert_eq!(
        request.origin().ascii_serialization(),
        "https://accounts.google.com"
    );
    let field = |key| fields.get(key).map(std::borrow::Cow::as_ref);
    assert_eq!(field("scope"), Some("openid email"));
    assert_eq!(field("redirect_uri"), Some("http://127.0.0.1:47113/"));
    assert_eq!(field("response_type"), Some("code"));
    assert_eq!(field("state"), Some("state-for-this-request"));
    assert_eq!(field("code_challenge_method"), Some("S256"));
    assert_eq!(
        field("code_challenge"),
        Some("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
    );
    assert!(!request.as_str().contains("only-for-token-exchange"));
    assert!(!request.as_str().contains("dBjftJeZ4CVP"));
    Ok(())
}

#[test]
fn callback_requires_its_loopback_redirect_and_one_matching_state() -> Result<()> {
    let redirect = Url::parse("http://127.0.0.1:47113/")?;
    for (url, expected) in [
        ("http://127.0.0.1:47113/?state=session&code=signed-in", true),
        (
            "http://127.0.0.1:47114/?state=session&code=foreign-port",
            false,
        ),
        (
            "http://127.0.0.1:47113/other?state=session&code=foreign-path",
            false,
        ),
        (
            "https://example.com/?state=session&code=foreign-host",
            false,
        ),
        (
            "http://127.0.0.1:47113/?state=other&code=wrong-state",
            false,
        ),
        ("http://127.0.0.1:47113/?code=missing-state", false),
        (
            "http://127.0.0.1:47113/?state=session&state=other&code=ambiguous",
            false,
        ),
        (
            "http://127.0.0.1:47113/?state=session&code=first&code=second",
            false,
        ),
    ] {
        assert_eq!(
            callback_code(&Url::parse(url)?, &redirect, "session").is_ok(),
            expected
        );
    }
    let referrer = Url::parse("http://127.0.0.1:47113/?state=session&code=signed-in")?;
    assert_eq!(
        callback_code(&referrer, &redirect, "session")?.as_deref(),
        Some("signed-in")
    );
    let denied = Url::parse("http://127.0.0.1:47113/?state=session&error=access_denied")?;
    assert_eq!(callback_code(&denied, &redirect, "session")?, None);
    Ok(())
}

#[test]
fn loopback_http_ignores_wrong_state_and_receives_the_browser_code() -> Result<()> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    let redirect = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    let mut wrong_url = redirect.clone();
    wrong_url.set_query(Some("state=foreign&code=wrong"));
    let mut right_url = redirect.clone();
    right_url.set_query(Some("state=mine&code=right"));
    let browser = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .build()?;
    let receiving = std::thread::spawn(|| wait_for_browser(listener, redirect, "mine".to_owned()));
    let wrong = browser.get(wrong_url).send()?;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    let right = browser.get(right_url).send()?;
    assert_eq!(right.status(), StatusCode::OK);
    assert_eq!(
        right.headers().get(header::CACHE_CONTROL),
        Some(&header::HeaderValue::from_static("no-store"))
    );
    drop(wrong);
    drop(right);
    drop(browser);
    let code = receiving
        .join()
        .map_err(|_| anyhow!("the loopback receiver panicked"))??;
    assert_eq!(code.as_deref(), Some("right"));
    Ok(())
}

#[test]
fn saved_login_is_private_and_does_not_follow_a_different_origin_or_client() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("ctx-test-login-{}", random_value()?));
    fs::create_dir(&dir)?;
    let path = dir.join("member-login.json");
    let login = SavedLogin {
        origin: "https://ctx.example".to_owned(),
        client_id: "client".to_owned(),
        token: "identity-token".to_owned(),
        refresh_token: "refresh".to_owned(),
        expires_at: Utc::now() + chrono::Duration::minutes(1),
    };
    login.save(&path)?;
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    let login = SavedLogin::load(&path)?;
    assert!(login.matches("https://ctx.example", "client"));
    assert!(!login.matches("https://other.example", "client"));
    assert!(!login.matches("https://ctx.example", "different-client"));
    assert!(!login.matches("http://ctx.example", "client"));
    fs::remove_file(path)?;
    fs::remove_dir(dir)?;
    Ok(())
}
