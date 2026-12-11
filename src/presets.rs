//! Preset aliases, yt-dlp's `-t` / `--preset-alias`.
//!
//! ```text
//! ytgrab -t mp3 URL
//! ```
//!
//! expands to a set of options before the command line is parsed. Only the
//! presets that can be honoured completely are offered.

use std::ffi::OsString;

/// What a preset turns into.
pub fn preset_args(name: &str) -> Option<Vec<&'static str>> {
    match name {
        "mp3" => Some(vec!["-x", "--audio-format", "mp3"]),
        "aac" => Some(vec!["-x", "--audio-format", "m4a"]),
        "mp4" => Some(vec![
            "-f",
            "bestvideo[ext=mp4]+bestaudio[ext=m4a]/best[ext=mp4]/best",
        ]),
        "mkv" => Some(vec!["-f", "bestvideo+bestaudio/best"]),
        "sleep" => Some(vec!["--sleep-requests", "5"]),
        _ => None,
    }
}

/// The names that can be used with `-t`.
pub fn names() -> Vec<&'static str> {
    vec!["mp3", "aac", "mp4", "mkv", "sleep"]
}

/// Replace every `-t NAME` / `--preset-alias NAME` with the options it stands
/// for. An unknown name is an error.
pub fn expand(args: Vec<OsString>) -> Result<Vec<OsString>, String> {
    let Some(program) = args.first().cloned() else {
        return Ok(args);
    };

    let mut out = vec![program];
    let mut iter = args.into_iter().skip(1).peekable();

    while let Some(arg) = iter.next() {
        let text = arg.to_string_lossy().to_string();

        let (preset, inline) = if text == "-t" || text == "--preset-alias" {
            (iter.next().map(|v| v.to_string_lossy().to_string()), None)
        } else if let Some(rest) = text.strip_prefix("--preset-alias=") {
            (Some(rest.to_string()), None)
        } else {
            (None, Some(arg.clone()))
        };

        if let Some(inline) = inline {
            out.push(inline);
            continue;
        }

        match preset.as_deref().map(|name| (name, preset_args(name))) {
            Some((_name, Some(flags))) => out.extend(flags.into_iter().map(OsString::from)),
            Some((name, None)) => {
                return Err(format!(
                    "unknown preset `{name}` (try one of: {})",
                    names().join(", ")
                ));
            }
            None => {}
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(args: &[OsString]) -> Vec<String> {
        args.iter().map(|a| a.to_string_lossy().to_string()).collect()
    }

    #[test]
    fn mp3_becomes_audio_extraction() {
        let args = expand(vec![
            OsString::from("ytgrab"),
            OsString::from("-t"),
            OsString::from("mp3"),
            OsString::from("URL"),
        ])
        .unwrap();
        assert_eq!(
            text(&args),
            vec!["ytgrab", "-x", "--audio-format", "mp3", "URL"]
        );
    }

    #[test]
    fn the_long_form_works_too() {
        for form in ["--preset-alias mp3", "--preset-alias=mp3"] {
            let words: Vec<&str> = form.split(' ').collect();
            let mut args = vec![OsString::from("ytgrab")];
            args.extend(words.iter().map(OsString::from));
            args.push(OsString::from("URL"));
            assert_eq!(
                text(&expand(args).unwrap()),
                vec!["ytgrab", "-x", "--audio-format", "mp3", "URL"],
                "for {form}"
            );
        }
    }

    #[test]
    fn other_presets_map_to_something_usable() {
        assert!(preset_args("mp4").unwrap().contains(&"-f"));
        assert!(preset_args("mkv").unwrap().contains(&"-f"));
        assert!(preset_args("aac").unwrap().contains(&"-x"));
        assert!(preset_args("sleep").is_some());
        assert!(preset_args("nonsense").is_none());
    }

    #[test]
    fn an_unknown_preset_is_an_error() {
        let result = expand(vec![
            OsString::from("ytgrab"),
            OsString::from("-t"),
            OsString::from("nope"),
        ]);
        let message = result.unwrap_err();
        assert!(message.contains("unknown preset `nope`"), "{message}");
        assert!(message.contains("mp3"), "the message should list the presets");
    }

    #[test]
    fn plain_arguments_are_untouched() {
        let args = vec![
            OsString::from("ytgrab"),
            OsString::from("-f"),
            OsString::from("18"),
            OsString::from("URL"),
        ];
        assert_eq!(text(&expand(args.clone()).unwrap()), text(&args));
    }
}
