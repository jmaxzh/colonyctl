//! The board as a browser gets it from a real hub: the built page with its
//! Content-Security-Policy, every file it references, the one-time login link and what
//! the board's cookie may do (`docs/api.md` §2).
//!
//! The hub serves `web/dist`. Build it first (`pnpm install --frozen-lockfile` and
//! `pnpm build` in `web/`); without it the hub serves a page saying the board was not
//! built, which is what this test checks then.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use colonyctl_testkit::{TestCluster, TestResult, fake_codex};
use reqwest::header::{
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, LOCATION, ORIGIN, SET_COOKIE,
};
use serde_json::json;

const CSP: &str =
    "default-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'";

fn dist() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/dist")
}

fn client() -> TestResult<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// The values of `attr="..."` in `html`.
fn attribute_values(html: &str, attr: &str) -> Vec<String> {
    let needle = format!("{attr}=\"");
    html.match_indices(&needle)
        .filter_map(|(at, _)| {
            let rest = &html[at + needle.len()..];
            rest.find('"').map(|end| rest[..end].to_owned())
        })
        .collect()
}

/// Paths `assets/<file>` named inside a script or stylesheet (dynamic imports, preloads).
fn asset_references(text: &str) -> Vec<String> {
    text.match_indices("assets/")
        .map(|(at, _)| {
            let rest = &text[at..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || "/._-".contains(c)))
                .unwrap_or(rest.len());
            format!("/{}", &rest[..end])
        })
        .filter(|path| path.ends_with(".js") || path.ends_with(".css"))
        .collect()
}

/// Every `<script>` element has a `src` and no content: the CSP allows no inline script.
fn assert_no_inline_scripts(html: &str) {
    for (at, _) in html.match_indices("<script") {
        let tag_end = html[at..].find('>').map(|e| at + e).unwrap_or(html.len());
        let tag = &html[at..tag_end];
        assert!(tag.contains(" src=\""), "inline script: {tag}");
        let close = html[tag_end..].find("</script>").map(|e| tag_end + e);
        let body = close.map(|c| html[tag_end + 1..c].trim()).unwrap_or("");
        assert!(body.is_empty(), "script with content: {tag}");
    }
    assert!(!html.contains("<style"), "inline style element");
    assert!(!html.contains(" style=\""), "inline style attribute");
    assert!(
        !html.contains(" onload=") && !html.contains(" onclick="),
        "event handler attribute"
    );
}

#[tokio::test]
async fn the_board_loads_under_its_csp_and_its_cookie_is_limited() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    let base = cluster.hub()?.api_url();
    let http = client()?;
    let built = dist().join("index.html").is_file();

    // The page and every file it references, all from the hub itself, all with the CSP.
    let page = http.get(format!("{base}/")).send().await?;
    assert_eq!(page.status(), 200);
    assert_eq!(page.headers()[CONTENT_SECURITY_POLICY], CSP);
    assert!(
        page.headers()[CONTENT_TYPE]
            .to_str()?
            .starts_with("text/html")
    );
    let html = page.text().await?;
    assert_no_inline_scripts(&html);
    if built {
        assert_eq!(html, std::fs::read_to_string(dist().join("index.html"))?);
        let mut queue: Vec<String> = ["src", "href"]
            .iter()
            .flat_map(|attr| attribute_values(&html, attr))
            .collect();
        let mut fetched = BTreeSet::new();
        while let Some(reference) = queue.pop() {
            if reference.starts_with("data:") {
                continue; // allowed for images (the favicon), nothing to fetch
            }
            assert!(
                reference.starts_with('/') && !reference.starts_with("//"),
                "not from the hub itself: {reference}"
            );
            if !fetched.insert(reference.clone()) {
                continue;
            }
            let response = http.get(format!("{base}{reference}")).send().await?;
            assert_eq!(response.status(), 200, "{reference}");
            assert_eq!(
                response.headers()[CONTENT_SECURITY_POLICY],
                CSP,
                "{reference}"
            );
            let kind = response.headers()[CONTENT_TYPE].to_str()?.to_owned();
            if reference.ends_with(".js") {
                assert!(kind.contains("javascript"), "{reference}: {kind}");
            } else if reference.ends_with(".css") {
                assert!(kind.starts_with("text/css"), "{reference}: {kind}");
            }
            let text = response.text().await?;
            if reference.ends_with(".css") {
                // Fonts and images inside stylesheets would need more than `'self'`.
                assert!(!text.contains("url(data:font"), "{reference} embeds a font");
            }
            queue.extend(asset_references(&text));
        }
        assert!(fetched.iter().any(|p| p == "/theme-init.js"), "{fetched:?}");
        assert!(
            fetched.iter().filter(|p| p.ends_with(".js")).count() >= 2,
            "{fetched:?}"
        );
        // A deep link of the board gets the page too.
        let deep = http.get(format!("{base}/jobs/7")).send().await?;
        assert_eq!(deep.text().await?, html);
    } else {
        eprintln!("web/dist is not built: checked the placeholder page only");
        assert!(html.contains("not built"));
    }

    // Without a credential the API refuses; the board's page does not need one.
    let anonymous = http.get(format!("{base}/api/v1/board")).send().await?;
    assert_eq!(anonymous.status(), 401);

    // The one-time login link sets the cookie and works once.
    let login = cluster.hub()?.board_login_url()?;
    let answer = http.get(&login).send().await?;
    assert_eq!(answer.status(), 303);
    assert_eq!(answer.headers()[LOCATION], "/");
    let set_cookie = answer.headers()[SET_COOKIE].to_str()?.to_owned();
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");
    let cookie = set_cookie.split(';').next().unwrap_or_default().to_owned();
    assert!(cookie.starts_with("colonyctl_board="), "{cookie}");
    assert_eq!(http.get(&login).send().await?.status(), 401, "used twice");

    // The cookie reads the board snapshot and the event stream...
    let snapshot = http
        .get(format!("{base}/api/v1/board"))
        .header(COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(snapshot.status(), 200);
    let snapshot: serde_json::Value = snapshot.json().await?;
    assert!(snapshot["counts"].is_object(), "{snapshot}");
    let mut events = http
        .get(format!("{base}/api/v1/events"))
        .header(COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(events.status(), 200);
    assert!(
        events.headers()[CONTENT_TYPE]
            .to_str()?
            .starts_with("text/event-stream")
    );
    let first = tokio::time::timeout(Duration::from_secs(10), events.chunk())
        .await??
        .ok_or("the event stream ended")?;
    let first = String::from_utf8_lossy(&first).into_owned();
    assert!(first.contains("event: snapshot"), "{first}");
    drop(events);
    // ...and the other reads, as documented.
    let nodes = http
        .get(format!("{base}/api/v1/nodes"))
        .header(COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(nodes.status(), 200);

    // It never dispatches or waits, and changes state only with the hub's own Origin.
    let dispatch = http
        .post(format!("{base}/api/v1/jobs"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &base)
        .json(
            &json!({"agent": "tester", "prompt": "x", "dispatcher": {"kind": "cli"},
                      "workspace": {"kind": "directory", "path": cluster.workspace()}}),
        )
        .send()
        .await?;
    assert_eq!(dispatch.status(), 403);
    let wait = http
        .post(format!("{base}/api/v1/wait"))
        .header(COOKIE, &cookie)
        .header(ORIGIN, &base)
        .json(&json!({"jobs": [1], "timeoutS": 1}))
        .send()
        .await?;
    assert_eq!(wait.status(), 403);
    let stop = |origin: Option<&str>| {
        let mut request = http
            .post(format!("{base}/api/v1/jobs/1/stop"))
            .header(COOKIE, &cookie)
            .json(&json!({}));
        if let Some(origin) = origin {
            request = request.header(ORIGIN, origin);
        }
        request.send()
    };
    assert_eq!(stop(None).await?.status(), 403, "no Origin");
    assert_eq!(
        stop(Some("http://evil.test")).await?.status(),
        403,
        "foreign Origin"
    );
    // With the hub's Origin the request passes the checks (and there is no job #1).
    assert_eq!(stop(Some(&base)).await?.status(), 404);
    let bad_host = http
        .get(format!("{base}/api/v1/board"))
        .header(COOKIE, &cookie)
        .header(reqwest::header::HOST, "colonyctl.test")
        .send()
        .await?;
    assert_eq!(bad_host.status(), 403, "Host allow-list");

    cluster.shutdown().await
}
