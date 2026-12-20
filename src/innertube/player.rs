//! `player` endpoint: everything we know about a single video.

use serde_json::json;

use crate::error::{Error, Result};
use crate::innertube::client::InnerTube;
use crate::innertube::models::{Format, PlayerResponse, StreamingData};

/// Fetch the player payload for a video id.
pub async fn fetch(it: &InnerTube, video_id: &str) -> Result<PlayerResponse> {
    let mut body = it.context_object().await;
    body["videoId"] = json!(video_id);
    body["contentCheckOk"] = json!(true);
    body["racyCheckOk"] = json!(true);
    // `playbackContext` is only accepted by the web-flavoured clients; the
    // ANDROID client rejects the whole request with a 400 when it is present.
    if matches!(it.context().name, "WEB" | "MWEB") {
        body["playbackContext"] = json!({
            "contentPlaybackContext": {
                "html5Preference": "HTML5_PREF_WANTS"
            }
        });
    }

    let raw = it.post("player", body).await?;
    parse(raw)
}

/// Fetch the player payload using the TV client.
///
/// The TV client hands out URLs whose `n` parameter is a challenge rather
/// than a value; those have to be solved with the player's JavaScript before
/// the URL can be used.
pub async fn fetch_tv(it: &InnerTube, video_id: &str) -> Result<PlayerResponse> {
    let mut body = it.context_object().await;
    body["videoId"] = json!(video_id);
    body["contentCheckOk"] = json!(true);
    body["racyCheckOk"] = json!(true);
    body["playbackContext"] = json!({
        "contentPlaybackContext": {
            "html5Preference": "HTML5_PREF_WANTS",
            "signatureTimestamp": it.context().signature_timestamp.unwrap_or(0),
        }
    });

    let raw = it.post("player", body).await?;
    parse(raw)
}

fn parse(raw: serde_json::Value) -> Result<PlayerResponse> {
    let parsed: PlayerResponse = serde_json::from_value(raw)?;

    if !parsed.playability_status.is_ok() {
        return Err(Error::Unavailable(parsed.playability_status.message()));
    }
    if parsed
        .streaming_data
        .as_ref()
        .map(|s| s.formats.is_empty() && s.adaptive_formats.is_empty())
        .unwrap_or(true)
    {
        return Err(Error::Unavailable(
            "no playable streams in the player response".into(),
        ));
    }
    Ok(parsed)
}

/// All formats (progressive + adaptive) flattened into one list.
pub fn all_formats(streaming: &StreamingData) -> Vec<Format> {
    let mut v = streaming.formats.clone();
    v.extend(streaming.adaptive_formats.iter().cloned());
    v
}

// ---------------------------------------------------------------------------
// the `n` challenge
// ---------------------------------------------------------------------------

/// The throttling challenge in a URL, if there is one.
pub fn n_challenge(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == "n")
        .map(|(_, v)| v.into_owned())
}

/// Put a solved challenge back into a URL.
pub fn set_n_challenge(url: &str, solved: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_string();
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .filter(|(k, _)| k != "n")
        .collect();
    parsed.set_query(None);
    {
        let mut q = parsed.query_pairs_mut();
        for (k, v) in &pairs {
            q.append_pair(k, v);
        }
        q.append_pair("n", solved);
    }
    parsed.to_string()
}

/// Solve the `n` challenge of every format that has one.
///
/// This runs the player's JavaScript, which blocks for a moment, so it is
/// done on a blocking thread.
pub fn solve_n_challenges(formats: &mut [Format], player_js: &str) -> Result<()> {
    let (preprocessed, _) = crate::js::preprocess_player(player_js)?;
    solve_n_challenges_preprocessed(formats, &preprocessed)
}

/// Solve the challenges with an already preprocessed player script.
pub fn solve_n_challenges_preprocessed(
    formats: &mut [Format],
    preprocessed: &str,
) -> Result<()> {
    solve_urls(formats, preprocessed)
}

/// Turn every format into a usable URL: solve the `n` challenge and the
/// signature cipher.
pub fn solve_urls(formats: &mut [Format], preprocessed: &str) -> Result<()> {
    // Collect the challenges.
    let mut n_challenges: Vec<String> = Vec::new();
    let mut sig_challenges: Vec<String> = Vec::new();

    for f in formats.iter() {
        if let Some(url) = &f.url {
            if let Some(n) = n_challenge(url) {
                if !n_challenges.contains(&n) {
                    n_challenges.push(n);
                }
            }
        } else if let Some(cipher) = &f.signature_cipher {
            if let Some(parts) = parse_cipher(cipher) {
                if !sig_challenges.contains(&parts.s) {
                    sig_challenges.push(parts.s);
                }
            }
        }
    }

    if n_challenges.is_empty() && sig_challenges.is_empty() {
        return Ok(());
    }

    let solved = crate::js::solve_url_challenges(preprocessed, &n_challenges, &sig_challenges)?;

    // Put the answers back.
    for f in formats.iter_mut() {
        if let Some(url) = f.url.clone() {
            if let Some(n) = n_challenge(&url) {
                if let Some(index) = n_challenges.iter().position(|c| *c == n) {
                    f.url = Some(set_n_challenge(&url, &solved.n[index]));
                }
            }
        } else if let Some(cipher) = f.signature_cipher.clone() {
            if let Some(parts) = parse_cipher(&cipher) {
                if let Some(index) = sig_challenges.iter().position(|c| *c == parts.s) {
                    if let Ok(mut parsed) = url::Url::parse(&parts.url) {
                        parsed
                            .query_pairs_mut()
                            .append_pair(&parts.sp, &solved.sig[index]);
                        f.url = Some(parsed.to_string());
                    }
                }
            }
        }
    }

    Ok(())
}

/// The pieces of a `signatureCipher`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cipher {
    /// The URL, without the signature.
    pub url: String,
    /// The scrambled signature.
    pub s: String,
    /// The query parameter the solved signature goes into (`sig` or `lsig`).
    pub sp: String,
}

/// Split `s=...&sp=sig&url=...` into its parts.
pub fn parse_cipher(cipher: &str) -> Option<Cipher> {
    let mut s = None;
    let mut sp = "sig".to_string();
    let mut url = None;

    for (key, value) in url::form_urlencoded::parse(cipher.as_bytes()) {
        match key.as_ref() {
            "s" => s = Some(value.to_string()),
            "sp" => sp = value.to_string(),
            "url" => url = Some(value.to_string()),
            _ => {}
        }
    }

    Some(Cipher {
        url: url?,
        s: s?,
        sp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_cipher() {
        let cipher = "s=ABC123&sp=sig&url=https%3A%2F%2Fexample.com%2Fvideoplayback%3Fitag%3D140";
        let parts = parse_cipher(cipher).unwrap();
        assert_eq!(parts.s, "ABC123");
        assert_eq!(parts.sp, "sig");
        assert_eq!(parts.url, "https://example.com/videoplayback?itag=140");
    }

    #[test]
    fn the_signature_parameter_name_is_kept() {
        let cipher = "s=XYZ&sp=lsig&url=https%3A%2F%2Fexample.com%2Fx";
        assert_eq!(parse_cipher(cipher).unwrap().sp, "lsig");
    }

    #[test]
    fn a_cipher_without_a_url_is_rejected() {
        assert!(parse_cipher("s=ABC&sp=sig").is_none());
        assert!(parse_cipher("url=https%3A%2F%2Fx").is_none());
        assert!(parse_cipher("garbage").is_none());
    }
}
