//! Lyrics translation. One keyless Google Translate request per song returns
//! both the romanization (`dt=rm`) and the English meaning (`dt=t`) of every
//! line; lines already in English come back empty.

use crate::api::Api;
use anyhow::{Context, Result, bail};
use serde_json::Value;

const ENDPOINT: &str = "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl=en&dt=t&dt=rm";

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Gloss {
    /// Latin-script reading, for lines written in another script.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roman: Option<String>,
    /// English meaning, for lines not already in English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meaning: Option<String>,
}

impl Gloss {
    pub fn is_empty(&self) -> bool {
        self.roman.is_none() && self.meaning.is_none()
    }
}

/// Text in a script other than Latin (Tamil, Devanagari, Hangul…): worth
/// translating ahead of the user asking.
pub fn non_latin(text: &str) -> bool {
    text.chars().any(|c| c.is_alphabetic() && c > '\u{24F}')
}

/// Letters and digits only, lowercased: "Hello, there!" matches "hello there".
fn same(a: &str, b: &str) -> bool {
    let key = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    key(a) == key(b)
}

/// One gloss per line, in order.
pub async fn gloss(api: &Api, lines: &[impl AsRef<str>]) -> Result<Vec<Gloss>> {
    let lines: Vec<&str> = lines.iter().map(|l| l.as_ref().trim()).collect();
    let mut out = vec![Gloss::default(); lines.len()];
    let text = lines.join("\n");
    if text.trim().is_empty() {
        return Ok(out);
    }
    // POSTed as a form: a song's worth of percent-encoded Indic text outgrows a URL.
    let body = reqwest::Url::parse_with_params("http://x/", [("q", text.as_str())])?.query().unwrap_or_default().to_string();
    let resp = api
        .http
        .post(ENDPOINT)
        .header("content-type", "application/x-www-form-urlencoded;charset=utf-8")
        .body(body)
        .send()
        .await
        .context("POST translate")?;
    if !resp.status().is_success() {
        bail!("translate: HTTP {}", resp.status());
    }
    let v: Value = resp.json().await.context("decoding translate response")?;
    if v[2].as_str() == Some("en") {
        return Ok(out);
    }
    let segs = v[0].as_array().context("translate: no sentences in the response")?;
    // Sentences may split a line, so the source text's newlines mark where each
    // line's meaning ends. The romanization is one string with the same newlines.
    let mut meanings = vec![String::new()];
    let mut roman = String::new();
    for s in segs {
        match (s[0].as_str(), s[1].as_str()) {
            (Some(t), Some(src)) => {
                meanings.last_mut().expect("a line").push_str(t.trim_end_matches('\n'));
                for _ in src.matches('\n') {
                    meanings.push(String::new());
                }
            }
            _ => roman.push_str(s[3].as_str().unwrap_or_default()),
        }
    }
    let roman: Vec<&str> = roman.split('\n').collect();
    // Misaligned output would gloss the wrong lines: drop it instead.
    let roman_aligned = roman.len() == lines.len();
    let meanings_aligned = meanings.len() == lines.len();
    for (i, (g, line)) in out.iter_mut().zip(&lines).enumerate() {
        let r = roman.get(i).filter(|_| roman_aligned).map(|r| r.trim()).filter(|r| !r.is_empty() && !same(r, line));
        let m = meanings.get(i).filter(|_| meanings_aligned).map(|m| m.trim()).filter(|m| !m.is_empty() && !same(m, line) && !r.is_some_and(|r| same(m, r)));
        g.roman = r.map(String::from);
        g.meaning = m.map(String::from);
    }
    Ok(out)
}
