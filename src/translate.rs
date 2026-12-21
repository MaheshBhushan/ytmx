//! Lyrics translation. One keyless Google Translate request per song returns
//! both the romanization (`dt=rm`) and the English meaning (`dt=t`) of every
//! line; lines already in English come back empty.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::sync::LazyLock;
use std::time::Duration;

const ENDPOINT: &str = "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl=en&dt=t&dt=rm";

/// HTTP/1.1 only: Google answers reqwest's HTTP/2 requests to this endpoint
/// with a 429 "Sorry…" bot page, while the same request over HTTP/1.1 passes.
static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(crate::api::USER_AGENT)
        .http1_only()
        .gzip(true)
        .timeout(Duration::from_secs(20))
        .build()
        .expect("TLS backend initializes")
});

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

/// Lowercased words, split at anything not a letter or digit.
fn words(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase)
}

/// A lowercase letter without its diacritic.
fn plain(c: char) -> char {
    match c {
        'ā' | 'á' | 'à' | 'â' | 'ä' | 'ã' => 'a',
        'ē' | 'é' | 'è' | 'ê' | 'ë' => 'e',
        'ī' | 'í' | 'ì' | 'î' | 'ï' => 'i',
        'ō' | 'ó' | 'ò' | 'ô' | 'ö' | 'õ' => 'o',
        'ū' | 'ú' | 'ù' | 'û' | 'ü' => 'u',
        'ṛ' | 'ṝ' => 'r',
        'ṭ' => 't',
        'ḍ' => 'd',
        'ṇ' | 'ñ' => 'n',
        'ś' | 'ṣ' => 's',
        'ḷ' => 'l',
        'ṃ' | 'ṁ' => 'm',
        'ḥ' => 'h',
        c => c,
    }
}

/// A word without its "h"s and doubled letters: "ōō" and "oh" are both "o".
fn vowels(word: &str) -> String {
    let mut out = String::new();
    for c in word.chars().map(plain).filter(|&c| c != 'h') {
        if !out.ends_with(c) {
            out.push(c);
        }
    }
    out
}

/// Consonants of a lowercase word with one spelling per sound, so respellings
/// compare equal: "thangkaa"/"tanga", "shappu"/"shape", "sādhu"/"sadhu".
fn skeleton(word: &str) -> String {
    let chars: Vec<char> = word.chars().map(plain).collect();
    let mut out = String::new();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let digraph = match (c, chars.get(i + 1)) {
            ('p', Some('h')) => Some('f'),
            ('s' | 'c', Some('h')) => Some('s'),
            ('z', Some('h')) => Some('l'),
            _ => None,
        };
        i += if digraph.is_some() { 2 } else { 1 };
        let sound = match digraph.unwrap_or(c) {
            'h' | 'a' | 'e' | 'i' | 'o' | 'u' | 'y' => continue,
            'w' => 'v',
            'b' => 'p',
            'g' | 'c' | 'q' => 'k',
            'd' => 't',
            'z' | 'j' | 'x' => 's',
            s => s,
        };
        if !out.ends_with(sound) {
            out.push(sound);
        }
    }
    out
}

/// Google respells words it cannot translate, so a "meaning" can be the
/// pronunciation again ("Awa shape up pub pub ba" for "ava shappu up pub pub
/// paa"). True when 80% of its distinct words sound like words of `said`.
fn echoes(meaning: &str, said: &str) -> bool {
    let meant: std::collections::HashSet<String> = words(meaning).collect();
    // Without consonants ("I", "you") every skeleton is empty and would match.
    let sound = if meant.iter().all(|w| skeleton(w).is_empty()) { vowels } else { skeleton };
    let heard: std::collections::HashSet<String> = words(said).map(|w| sound(&w)).collect();
    let hits = meant.iter().filter(|w| heard.contains(&sound(w))).count();
    !meant.is_empty() && hits * 5 >= meant.len() * 4
}

/// One gloss per line, in order.
pub async fn gloss(lines: &[impl AsRef<str>]) -> Result<Vec<Gloss>> {
    let lines: Vec<&str> = lines.iter().map(|l| l.as_ref().trim()).collect();
    let mut out = vec![Gloss::default(); lines.len()];
    let text = lines.join("\n");
    if text.trim().is_empty() {
        return Ok(out);
    }
    // POSTed as a form: a song's worth of percent-encoded Indic text outgrows a URL.
    let body = reqwest::Url::parse_with_params("http://x/", [("q", text.as_str())])?.query().unwrap_or_default().to_string();
    let resp = HTTP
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
        let m = meanings.get(i).filter(|_| meanings_aligned).map(|m| m.trim()).filter(|m| !m.is_empty() && !same(m, line) && !echoes(m, r.unwrap_or(line)));
        g.roman = r.map(String::from);
        g.meaning = m.map(String::from);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::echoes;

    #[test]
    fn respelled_pronunciations_are_echoes() {
        for (meaning, said) in [
            ("Awa shape up pub pub ba", "ava shappu up pub pub paa"),
            ("Aarariraro-raro-raro, arariraro", "aaraariraaroa-raaroa-raaroa, aaraariraaroa"),
            ("Hey Tanga Tanga Tanga", "hae thangaa thangaa thangkaa"),
            ("Sadhu Batashi Jodh", "sādhu batāśī jōṛa"),
            ("Darshan", "darshanaa"),
            ("Sajna, Sajna, Sajna", "sajana, sajana, sajana"),
            ("Oh, oh", "ō ōō"),
        ] {
            assert!(echoes(meaning, said), "{meaning:?} should echo {said:?}");
        }
    }

    #[test]
    fn translations_are_kept() {
        for (meaning, said) in [
            ("Gold is yours", "thangkamae unnaththaan"),
            ("I", "yo"),
            ("You", "ae"),
            ("Flicker, ha-ha-ha, hahaha, ha", "minukki, ha-ha-ha, hahaha, ha"),
            ("Black and White Eye", "plaak and whyit kannu"),
            ("Rajati Rajan I am raw Ravana", "rajaathi raajan naan raw-vaana raavanaa"),
            ("Lord Sri Purandara Vitthala's queen", "oḍeya śrī purandara viṭhṭhalana rāṇi"),
            ("I became a rowdy romantic", "ravudipaiya romantic aanaen"),
        ] {
            assert!(!echoes(meaning, said), "{meaning:?} is a translation of {said:?}");
        }
    }
}
