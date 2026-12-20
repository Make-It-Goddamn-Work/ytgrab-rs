//! Solving YouTube's `n` (throttling) and `sig` (signature) challenges.
//!
//! Some InnerTube clients hand back URLs whose `n` parameter is a puzzle
//! instead of a value. The answer is computed by a function inside YouTube's
//! player JavaScript, so the only way to solve it is to run that JavaScript.
//!
//! Instead of requiring `deno`, `node` or `bun` on the user's machine (which
//! is what yt-dlp does), we embed [QuickJS](https://bellard.org/quickjs/) via
//! the `rquickjs` crate. The solver itself is the Unlicense code from
//! [yt-dlp/ejs](https://github.com/yt-dlp/ejs), vendored in `vendor/ejs/`.
//!
//! It works statically on the player's *source*: the solver parses
//! `base.js`, finds the function that fills in the `n` and `sig` query
//! parameters of a `URL` object, rewrites it into a standalone function and
//! calls it with the challenge. No browser environment is involved.

use rquickjs::{Context, Function, Runtime};

use crate::error::{Error, Result};

const LIB_JS: &str = include_str!("../vendor/ejs/lib.min.js");
const CORE_JS: &str = include_str!("../vendor/ejs/core.min.js");

/// Solve every `n` challenge in one go.
///
/// `player_js` is the contents of YouTube's `base.js`. The returned vector
/// has one entry per challenge, in the same order.
///
/// This blocks for a few hundred milliseconds (parsing the player script
/// dominates), so call it from a blocking thread.
pub fn solve_challenges(player_js: &str, challenges: &[String]) -> Result<Vec<String>> {
    let (preprocessed, _) = preprocess_player(player_js)?;
    solve_preprocessed(&preprocessed, challenges)
}

/// Turn the player script into the small piece of JavaScript that actually
/// computes the challenge, so it can be reused for several videos.
///
/// Parsing the player script is the expensive part (a couple of megabytes of
/// JavaScript through a recursive descent parser), and it does not change
/// between videos of the same session.
pub fn preprocess_player(player_js: &str) -> Result<(String, String)> {
    let context = new_context()?;

    let payload = serde_json::json!({
        "type": "player",
        "player": player_js,
        "requests": [],
        "output_preprocessed": true,
    });

    let raw = call_solver(&context, &payload)?;

    let doc: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| Error::other(format!("bad solver output: {e}")))?;
    let preprocessed = doc
        .get("preprocessed_player")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::other("the solver did not return a preprocessed player"))?
        .to_string();

    Ok((preprocessed, raw))
}

/// Solve challenges with an already preprocessed player.
pub fn solve_preprocessed(preprocessed: &str, challenges: &[String]) -> Result<Vec<String>> {
    let solved = solve_url_challenges(preprocessed, challenges, &[])?;
    Ok(solved.n)
}

/// What the solver figured out for a list of URLs.
#[derive(Debug, Default)]
pub struct Solved {
    /// The solved `n` values, in the order they were asked for.
    pub n: Vec<String>,
    /// The solved signature values, in the order they were asked for.
    pub sig: Vec<String>,
}

/// Solve `n` (throttling) and `sig` (signature) challenges in one call.
pub fn solve_url_challenges(
    preprocessed: &str,
    n_challenges: &[String],
    sig_challenges: &[String],
) -> Result<Solved> {
    if n_challenges.is_empty() && sig_challenges.is_empty() {
        return Ok(Solved::default());
    }
    let context = new_context()?;

    let mut requests = Vec::new();
    if !n_challenges.is_empty() {
        requests.push(serde_json::json!({"type": "n", "challenges": n_challenges}));
    }
    if !sig_challenges.is_empty() {
        requests.push(serde_json::json!({"type": "sig", "challenges": sig_challenges}));
    }

    let payload = serde_json::json!({
        "type": "preprocessed",
        "preprocessed_player": preprocessed,
        "requests": requests,
    });

    let raw = call_solver(&context, &payload)?;

    let mut solved = Solved::default();
    for (index, response) in parse_responses(&raw)?.into_iter().enumerate() {
        let is_sig = index > 0 || n_challenges.is_empty();
        let wanted = if is_sig { sig_challenges } else { n_challenges };
        let mut values = Vec::with_capacity(wanted.len());
        for challenge in wanted {
            let value = response
                .get(challenge)
                .and_then(|v| v.as_str())
                .ok_or_else(|| Error::other(format!("no solution for challenge {challenge}")))?;
            values.push(value.to_string());
        }
        if is_sig {
            solved.sig = values;
        } else {
            solved.n = values;
        }
    }
    Ok(solved)
}

/// The `data` object of every response, or an error if the solver failed.
fn parse_responses(raw: &str) -> Result<Vec<serde_json::Map<String, serde_json::Value>>> {
    let doc: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| Error::other(format!("bad solver output: {e}")))?;
    let responses = doc
        .get("responses")
        .and_then(|r| r.as_array())
        .ok_or_else(|| Error::other("the solver returned no responses"))?;

    let mut out = Vec::new();
    for response in responses {
        if response.get("type").and_then(|t| t.as_str()) == Some("error") {
            let message = response
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown error");
            return Err(Error::other(format!("the solver failed: {message}")));
        }
        let data = response
            .get("data")
            .and_then(|d| d.as_object())
            .cloned()
            .ok_or_else(|| Error::other("the solver returned no solutions"))?;
        out.push(data);
    }
    Ok(out)
}

/// A runtime with the solver scripts loaded.
fn new_context() -> Result<Context> {
    let runtime = Runtime::new()?;
    // Meriyah is a recursive descent parser and the player script is a
    // couple of megabytes, which is deeper than QuickJS's default stack.
    runtime.set_max_stack_size(64 * 1024 * 1024);
    let context = Context::full(&runtime)?;

    // The library script defines `lib`; the core script uses the `meriyah`
    // and `astring` globals it provides.
    context.with(|ctx| {
        ctx.eval::<(), _>(LIB_JS)?;
        ctx.eval::<(), _>("Object.assign(globalThis, lib);")?;
        ctx.eval::<(), _>(CORE_JS)?;
        Ok::<(), rquickjs::Error>(())
    })?;

    Ok(context)
}

/// Hand a payload to the solver and return its JSON reply.
fn call_solver(context: &Context, payload: &serde_json::Value) -> Result<String> {
    context.with(|ctx| {
        let global = ctx.globals();
        let jsc: Function = global
            .get("jsc")
            .map_err(|e| Error::other(format!("no solver in the JS runtime: {e}")))?;

        // The solver takes an object, not a JSON string.
        let json = serde_json::to_string(payload)
            .map_err(|e| Error::other(format!("could not encode the solver input: {e}")))?;
        let input = ctx
            .json_parse(json)
            .map_err(|e| Error::other(format!("could not build the solver input: {e}")))?;

        let result = jsc
            .call::<(rquickjs::Value,), rquickjs::Value>((input,))
            .map_err(|e| Error::other(format!("the solver failed: {e}")))?;

        // The solver answers with an object.
        let out = ctx
            .json_stringify(result)
            .map_err(|e| Error::other(format!("could not read the solver output: {e}")))?
            .ok_or_else(|| Error::other("the solver returned nothing"))?
            .to_string()?;

        Ok::<String, Error>(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solver_loads() {
        // Loading the scripts must not blow up; this also proves the
        // vendored files are intact.
        let runtime = Runtime::new().unwrap();
        let context = Context::full(&runtime).unwrap();
        context
            .with(|ctx| {
                ctx.eval::<(), _>(LIB_JS).unwrap();
                ctx.eval::<(), _>("Object.assign(globalThis, lib);").unwrap();
                ctx.eval::<(), _>(CORE_JS).unwrap();
                Ok::<(), rquickjs::Error>(())
            })
            .unwrap();
    }

    #[test]
    fn solves_both_kinds() {
        let raw = r#"{"type":"result","responses":[
            {"type":"result","data":{"n1":"solvedn"}},
            {"type":"result","data":{"s1":"solvedsig"}}
        ]}"#;
        let responses = parse_responses(raw).unwrap();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0].get("n1").unwrap(), "solvedn");
        assert_eq!(responses[1].get("s1").unwrap(), "solvedsig");
    }

    #[test]
    fn reports_solver_errors() {
        let raw = r#"{"type":"result","responses":[{"type":"error","error":"boom"}]}"#;
        assert!(parse_responses(raw).is_err());
    }
}

#[cfg(test)]
mod quickjs_tests {
    use super::*;

    /// The solver must work inside QuickJS, not just in node: meriyah is a
    /// recursive descent parser and the player script is huge.
    #[test]
    #[ignore = "needs a player script; set YTGAB_TEST_PLAYER to a base.js path"]
    fn solves_a_real_challenge() {
        let Ok(path) = std::env::var("YTGAB_TEST_PLAYER") else {
            eprintln!("set YTGAB_TEST_PLAYER to a base.js path to run this test");
            return;
        };
        let player = std::fs::read_to_string(path).unwrap();
        let challenge = "lIJCGe0SUkJKYksZFr";
        let solved = solve_challenges(&player, &[challenge.to_string()]).unwrap();
        assert!(!solved[0].is_empty());
        assert_ne!(solved[0], challenge, "the challenge should have been solved");
    }
}
