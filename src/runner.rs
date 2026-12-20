//! Orchestration: glue InnerTube, format selection, downloading and muxing
//! together into the commands the user actually types.

use std::path::{Path, PathBuf};

use indicatif::MultiProgress;
use serde_json::json;

use crate::cli::Cli;
use crate::download::Downloader;
use crate::error::{Error, Result};
use crate::formats::{self, Selector};
use crate::innertube::browse;
use crate::innertube::client::{ClientContext, InnerTube};
use crate::innertube::models::{CaptionTrack, Format, PlayerResponse, VideoDetails};
use crate::innertube::player;
use crate::mux::{self, Meta};
use crate::output::{self, TemplateVars};
use crate::subtitles;
use crate::url::{self, Target};

/// The TV client, used when the Android client's formats are refused.
///
/// Its URLs carry a throttling challenge, so the player script has to be
/// downloaded and run through the embedded JavaScript engine.
struct TvSource {
    jar: Option<std::sync::Arc<reqwest::cookie::Jar>>,
    /// The proxy, if one was given.
    proxy: Option<String>,
    watch: Option<crate::innertube::web::WatchPage>,
    player_js: Option<String>,
    /// The player script, reduced to the part that solves challenges. It is
    /// the same for every video of a session, so it is only built once.
    preprocessed: Option<String>,
    /// The session data, cached on disk so the next run does not have to
    /// download the watch page and the player script again.
    cache: Option<crate::cache::SessionCache>,
    /// Set when the cached session turned out to be stale.
    refreshed: bool,
}

impl TvSource {
    fn new(
        jar: Option<std::sync::Arc<reqwest::cookie::Jar>>,
        no_cache: bool,
        proxy: Option<String>,
    ) -> Self {
        Self {
            jar,
            proxy,
            watch: None,
            player_js: None,
            preprocessed: None,
            cache: if no_cache {
                None
            } else {
                crate::cache::SessionCache::open()
            },
            refreshed: false,
        }
    }

    /// The formats the TV client offers, with their challenges solved.
    async fn formats(&mut self, video_id: &str) -> Result<(PlayerResponse, Vec<Format>)> {
        let mut builder = reqwest::Client::builder().user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36",
        );
        if let Some(proxy) = &self.proxy {
            builder = builder.proxy(
                reqwest::Proxy::all(proxy)
                    .map_err(|e| Error::other(format!("bad proxy `{proxy}`: {e}")))?,
            );
        }
        let http = builder.build()?;

        // The session data (visitor id, player script, preprocessed player)
        // is the same for every video, so it is cached on disk and the next
        // run does not have to download or parse any of it again.
        if self.watch.is_none() {
            if let Some(cache) = &self.cache {
                if let Some(session) = cache.load() {
                    self.preprocessed = Some(session.preprocessed.clone());
                    self.player_js = Some(session.player_js.clone());
                    self.watch = Some(crate::innertube::web::WatchPage {
                        visitor_data: session.visitor_data,
                        signature_timestamp: session.signature_timestamp,
                        player_js_url: session.player_js_url,
                        api_key: String::new(),
                        client_version: String::new(),
                        upload_date: String::new(),
                    });
                }
            }
        }

        if self.watch.is_none() {
            self.watch = Some(crate::innertube::web::fetch(&http, video_id).await?);
        }
        let watch = self.watch.as_ref().expect("just fetched");

        let mut ctx = ClientContext::tv_samsung();
        ctx.proxy = self.proxy.clone();
        ctx.visitor_data = Some(watch.visitor_data.clone());
        ctx.signature_timestamp = Some(watch.signature_timestamp);
        let it = InnerTube::with_cookie_jar(ctx, self.jar.clone())?;

        // Solve the throttling challenges with the player's JavaScript.
        if self.preprocessed.is_none() {
            if self.player_js.is_none() {
                self.player_js = Some(
                    crate::innertube::web::fetch_player_js(&http, &watch.player_js_url).await?,
                );
            }
            let player_js = self.player_js.clone().expect("just fetched");
            let preprocessed = tokio::task::spawn_blocking(move || {
                crate::js::preprocess_player(&player_js).map(|(p, _)| p)
            })
            .await
            .map_err(|e| Error::other(format!("the solver thread died: {e}")))??;
            self.preprocessed = Some(preprocessed);
        }

        let player = match player::fetch_tv(&it, video_id).await {
            Ok(player) => player,
            Err(e) => {
                // A cached visitor id can go stale. Fetch a fresh session and
                // try once more.
                let message = e.to_string().to_lowercase();
                let stale = message.contains("login") || message.contains("reload");
                if !stale || self.refreshed {
                    return Err(e);
                }
                self.refreshed = true;
                if let Some(cache) = &self.cache {
                    cache.clear();
                }
                self.watch = None;
                self.player_js = None;
                self.preprocessed = None;
                return Box::pin(self.formats(video_id)).await;
            }
        };

        let formats =
            player::all_formats(player.streaming_data.as_ref().expect("streaming data"));
        let preprocessed = self.preprocessed.clone().expect("just built");
        let solved = tokio::task::spawn_blocking(move || {
            let mut formats = formats;
            player::solve_n_challenges_preprocessed(&mut formats, &preprocessed)?;
            Ok::<Vec<Format>, Error>(formats)
        })
        .await
        .map_err(|e| Error::other(format!("the solver thread died: {e}")))??;

        // Remember the session for the next run.
        if let Some(cache) = &self.cache {
            if let (Some(player_js), Some(preprocessed)) =
                (self.player_js.clone(), self.preprocessed.clone())
            {
                let mut session = crate::cache::Session {
                    visitor_data: watch.visitor_data.clone(),
                    signature_timestamp: watch.signature_timestamp,
                    player_js_url: watch.player_js_url.clone(),
                    player_js,
                    preprocessed,
                    fetched_at: 0,
                };
                let _ = cache.save(&mut session);
            }
        }

        Ok((player, solved))
    }
}

/// Context shared across every video in a playlist download.
#[derive(Debug, Clone, Default)]
struct PlaylistContext {
    id: String,
    title: String,
    index: Option<u64>,
}

pub async fn run(cli: Cli) -> Result<()> {
    // A URL on the command line, or a list of them in a file.
    let urls: Vec<String> = match (&cli.url, &cli.batch_file) {
        (_, Some(path)) => std::fs::read_to_string(path)?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect(),
        (Some(url), None) => vec![url.clone()],
        (None, None) => {
            return Err(Error::other(
                "a URL or --batch-file is required".to_string(),
            ))
        }
    };

    for url in urls {
        run_one(&cli, &url).await?;
    }
    Ok(())
}

/// Download one URL.
async fn run_one(cli: &Cli, url: &str) -> Result<()> {
    let target = url::parse(url)?;

    let ctx = ClientContext::by_name(&cli.client)
        .ok_or_else(|| Error::other(format!("unknown client `{}`", cli.client)))?;

    // Cookies are shared between the API client and the media downloader:
    // age-restricted videos need them on both.
    let jar = match (&cli.cookies, &cli.cookies_from_browser) {
        (Some(path), _) => {
            let jar = crate::cookies::load_jar(path)?;
            Some(std::sync::Arc::new(jar))
        }
        (None, Some(browser)) => {
            let cookies = crate::browser_cookies::extract(browser)?;
            if !cli.quiet {
                eprintln!(
                    "Read {} cookies from {browser}",
                    cookies.len()
                );
            }
            Some(std::sync::Arc::new(crate::browser_cookies::to_jar(&cookies)))
        }
        (None, None) => None,
    };

    // A proxy applies to the API calls and to the downloads.
    let mut ctx = ctx;
    ctx.proxy = cli.proxy.clone();

    let it = InnerTube::with_cookie_jar(ctx, jar.clone())?;

    // The archive of already downloaded videos.
    let archive = match &cli.download_archive {
        Some(path) => Some(crate::archive::Archive::load(path)?),
        None => None,
    };

    let timeout = if cli.socket_timeout > 0.0 {
        Some(std::time::Duration::from_secs_f64(cli.socket_timeout))
    } else {
        None
    };
    let mut dl = Downloader::build_with(it.user_agent(), jar.clone(), cli.proxy.clone(), timeout)?;
    dl.retries = cli.retries;
    dl.fragments = cli.fragments.max(1);
    dl.no_part = cli.no_part;
    dl.chunk_size = match cli.chunk_size.as_str() {
        "0" | "" => 0,
        v => crate::output::parse_size(v)
            .ok_or_else(|| Error::other(format!("bad --chunk-size value `{v}`")))?,
    };

    match target {
        Target::Video { id, playlist } => {
            // Like yt-dlp: a URL that carries a playlist downloads the
            // playlist unless --no-playlist is given.
            let want_playlist = !cli.no_playlist && (cli.playlist || playlist.is_some());
            match (want_playlist, playlist) {
                (true, Some(list)) => {
                    download_playlist(&it, &dl, cli, &list, jar.clone(), archive.as_ref()).await
                }
                _ => {
                    let outcome = download_video(
                        &it,
                        &dl,
                        cli,
                        &id,
                        &PlaylistContext::default(),
                        &mut TvSource::new(jar.clone(), cli.no_cache_dir, cli.proxy.clone()),
                        archive.as_ref(),
                    )
                    .await?;
                    if outcome == DownloadOutcome::Exists && cli.break_on_existing && !cli.quiet {
                        eprintln!("Breaking out: the file already exists");
                    }
                    Ok(())
                }
            }
        }
        Target::Playlist { id } => {
            download_playlist(&it, &dl, cli, &id, jar.clone(), archive.as_ref()).await
        }
        Target::Channel { url, tab } => {
            download_channel(&it, &dl, cli, &url, tab, jar.clone(), archive.as_ref()).await
        }
    }
}

async fn download_playlist(
    it: &InnerTube,
    dl: &Downloader,
    cli: &Cli,
    playlist_id: &str,
    jar: Option<std::sync::Arc<reqwest::cookie::Jar>>,
    archive: Option<&crate::archive::Archive>,
) -> Result<()> {
    if !cli.quiet {
        eprintln!("Fetching playlist {playlist_id} ...");
    }
    let items = browse::playlist(it, playlist_id).await?;
    if items.is_empty() {
        return Err(Error::other("playlist is empty"));
    }
    if !cli.quiet {
        eprintln!("Playlist has {} videos", items.len());
    }

    let ctx = PlaylistContext {
        id: playlist_id.to_string(),
        title: String::new(),
        index: None,
    };
    download_items(it, dl, cli, &items, &ctx, archive, jar).await
}

/// Download everything a channel has.
///
/// The videos of a channel are the "uploads" playlist, which is the channel id
/// with `UC` swapped for `UU`.
async fn download_channel(
    it: &InnerTube,
    dl: &Downloader,
    cli: &Cli,
    url: &str,
    tab: crate::url::ChannelTab,
    jar: Option<std::sync::Arc<reqwest::cookie::Jar>>,
    archive: Option<&crate::archive::Archive>,
) -> Result<()> {
    use crate::url::ChannelTab;

    let channel = browse::resolve_channel(it, url).await?;
    if !cli.quiet {
        eprintln!("Channel {} ({})", channel.id, url);
    }

    let ctx = PlaylistContext {
        id: channel.id.clone(),
        title: String::new(),
        index: None,
    };

    match tab {
        ChannelTab::Playlists => {
            // Browsing a channel page needs a PO token these days, so fall
            // back to reading the playlists off the page itself.
            let mut playlists = browse::channel_playlists(it, &channel.id, &channel.params)
                .await
                .unwrap_or_default();
            if playlists.is_empty() {
                let http = reqwest::Client::builder()
                    .user_agent(
                        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36",
                    )
                    .build()?;
                let page_url = format!("{}/playlists", url.trim_end_matches('/'));
                let data = crate::innertube::web::fetch_initial_data(&http, &page_url).await?;
                playlists = browse::playlists_from_page(&data);
            }
            if playlists.is_empty() {
                return Err(Error::other(
                    "YouTube did not return the playlists of this channel",
                ));
            }
            if !cli.quiet {
                eprintln!("Found {} playlists", playlists.len());
            }
            for (playlist_id, title) in playlists {
                if !cli.quiet {
                    eprintln!("Playlist: {title}");
                }
                let items = browse::playlist(it, &playlist_id).await?;
                let playlist_ctx = PlaylistContext {
                    id: playlist_id,
                    title,
                    index: None,
                };
                download_items(it, dl, cli, &items, &playlist_ctx, archive, jar.clone()).await?;
            }
            Ok(())
        }
        ChannelTab::Videos | ChannelTab::Shorts | ChannelTab::Streams => {
            let items = browse::channel_videos(it, &channel.id, tab).await?;
            if items.is_empty() {
                return Err(Error::other("this channel has no videos"));
            }
            download_items(it, dl, cli, &items, &ctx, archive, jar).await
        }
    }
}

/// Download a list of videos, honouring the playlist selectors.
async fn download_items(
    it: &InnerTube,
    dl: &Downloader,
    cli: &Cli,
    items: &[browse::PlaylistItem],
    ctx: &PlaylistContext,
    archive: Option<&crate::archive::Archive>,
    jar: Option<std::sync::Arc<reqwest::cookie::Jar>>,
) -> Result<()> {
    let mut failures = 0;
    let mut tv = TvSource::new(jar, cli.no_cache_dir, cli.proxy.clone());

    // Which items of the playlist to take.
    let picked = crate::playlist::select(
        items.len(),
        cli.playlist_start,
        cli.playlist_end,
        cli.playlist_items.as_deref(),
        cli.playlist_reverse,
        cli.playlist_random,
    );
    if picked.is_empty() {
        if !cli.quiet {
            eprintln!("The playlist selection is empty, nothing to do");
        }
        return Ok(());
    }

    let mut processed = 0usize;
    for position in picked {
        // Be nice to the server.
        if cli.sleep_requests > 0.0 && processed > 0 {
            tokio::time::sleep(std::time::Duration::from_secs_f64(cli.sleep_requests)).await;
        }
        let Some(item) = items.get(position) else {
            continue;
        };
        let mut item_ctx = ctx.clone();
        item_ctx.index = Some(position as u64 + 1);

        // The limit counts the videos that are processed, not only the ones
        // that are downloaded.
        if let Some(limit) = cli.max_downloads {
            if processed >= limit {
                break;
            }
        }
        processed += 1;

        // An archived video counts as "existing" for --break-on-existing.
        if cli.break_on_existing {
            if let Some(a) = archive {
                if a.contains(&item.video_id) {
                    if !cli.quiet {
                        eprintln!("Breaking out: the video is in the archive");
                    }
                    break;
                }
            }
        }

        match download_video(
            it,
            dl,
            cli,
            &item.video_id,
            &item_ctx,
            &mut tv,
            archive,
        )
        .await
        {
            Ok(DownloadOutcome::Downloaded) => {}
            Ok(DownloadOutcome::Skipped) => {}
            Ok(DownloadOutcome::Exists) => {
                if cli.break_on_existing {
                    if !cli.quiet {
                        eprintln!("Breaking out: the file already exists");
                    }
                    break;
                }
            }
            Err(e) => {
                failures += 1;
                eprintln!("error: {} failed: {e}", item.video_id);
            }
        }
    }

    if failures > 0 {
        return Err(Error::other(format!(
            "{failures} of {} videos failed",
            items.len()
        )));
    }
    Ok(())
}

async fn download_video(
    it: &InnerTube,
    dl: &Downloader,
    cli: &Cli,
    video_id: &str,
    pctx: &PlaylistContext,
    tv: &mut TvSource,
    archive: Option<&crate::archive::Archive>,
) -> Result<DownloadOutcome> {
    // The archive is checked before anything else: a video that was already
    // downloaded should not cost a single request.
    if let Some(archive) = archive {
        if archive.contains(video_id) {
            if !cli.quiet {
                eprintln!("Skipping {video_id}: already in the archive");
            }
            return Ok(DownloadOutcome::Skipped);
        }
    }

    // googlevideo serves some formats only in small windows and refuses
    // larger range requests with a 403. When that happens, mint a fresh URL
    // and fall back to the next best format.
    let mut failed_formats: Vec<i64> = Vec::new();
    // The Android client is tried first because it needs no JavaScript. If
    // googlevideo refuses its formats, the TV client is used instead: its
    // URLs work, but their throttling challenge has to be solved first.
    let mut use_tv = false;

    loop {
        let (player, formats) = if use_tv {
            tv.formats(video_id).await?
        } else {
            let player = player::fetch(it, video_id).await?;
            let streaming = player
                .streaming_data
                .as_ref()
                .ok_or_else(|| Error::Unavailable("no streaming data".into()))?;
            let formats = player::all_formats(streaming);
            (player, formats)
        };

        if cli.list_formats {
            print_formats(&formats);
            return Ok(DownloadOutcome::Skipped);
        }

        // List the available subtitles.
        if cli.list_subs {
            list_subtitles(&player);
            return Ok(DownloadOutcome::Skipped);
        }

        let details = player.video_details.clone().unwrap_or_default();

        // Only download videos whose title matches the filter.
        if let Some(filter) = &cli.match_filter {
            if !title_matches(filter, &details.title) {
                if !cli.quiet {
                    eprintln!("Skipping {video_id}: the title does not match the filter");
                }
                return Ok(DownloadOutcome::Skipped);
            }
        }

        // Only videos uploaded in a given window.
        if cli.dateafter.is_some() || cli.datebefore.is_some() {
            let after = match &cli.dateafter {
                Some(spec) => Some(
                    crate::dates::parse(spec)
                        .ok_or_else(|| Error::other(format!("bad --dateafter value `{spec}`")))?,
                ),
                None => None,
            };
            let before = match &cli.datebefore {
                Some(spec) => Some(
                    crate::dates::parse(spec)
                        .ok_or_else(|| Error::other(format!("bad --datebefore value `{spec}`")))?,
                ),
                None => None,
            };
            if let Some(upload) = upload_date(it, video_id).await {
                if !crate::dates::matches(&upload, after, before) {
                    if !cli.quiet {
                        eprintln!("Skipping {video_id}: it was uploaded outside the date range");
                    }
                    return Ok(DownloadOutcome::Skipped);
                }
            }
        }

        // A command to run before the download.
        if let Some(command) = &cli.exec_before_download {
            let mut vars = TemplateVars {
                title: details.title.clone(),
                id: video_id.to_string(),
                ext: String::new(),
                uploader: details.author.clone().unwrap_or_default(),
                duration_secs: details.duration_secs(),
                resolution: String::new(),
                format_id: String::new(),
                playlist_index: pctx.index,
                playlist_title: pctx.title.clone(),
                playlist_id: pctx.id.clone(),
                filepath: String::new(),
                filename: String::new(),
                epoch: chrono::Utc::now().timestamp() as u64,
            };
            vars.filepath = String::new();
            crate::exec::run(command, &vars, std::path::Path::new("")).await?;
        }

        // Drop the formats that are too big or too small. If nothing is
        // left the video is skipped, the way yt-dlp does it.
        let formats = filter_by_size(formats, cli)?;
        if formats.is_empty() {
            if !cli.quiet {
                eprintln!("Skipping {video_id}: no format fits the size limits");
            }
            return Ok(DownloadOutcome::Skipped);
        }

        let selector = Selector::parse(&cli.format)?;
        let selection = formats::select_excluding_with(
            &selector,
            &formats,
            cli.prefer_opus,
            &failed_formats,
            !failed_formats.is_empty(),
        )?;

        // Print the requested fields.
        let printed = print_fields(cli, &details, video_id, pctx, &selection);
        let _ = printed;

        // Printing implies "do not download", like yt-dlp, unless the user
        // explicitly asked for the sidecar files of a skipped download.
        if printed && !cli.skip_download {
            return Ok(DownloadOutcome::Skipped);
        }


        if cli.get_url {
            for f in selection.videos.iter().chain(selection.audios.iter()) {
                if let Some(url) = &f.url {
                    println!("{url}");
                }
            }
            return Ok(DownloadOutcome::Skipped);
        }

        if cli.dump_json {
            println!("{}", build_info_json(&player, &selection, video_id));
            return Ok(DownloadOutcome::Skipped);
        }

        // --skip-download skips the media, not the sidecar files.
        if cli.skip_download {
            let out_path = PathBuf::from(output::sanitize_path(&output::render(
                &output_template(cli),
                &TemplateVars {
                    title: details.title.clone(),
                    id: video_id.to_string(),
                    // The extension of the stream that was picked, so the
                    // sidecars land next to where the media would.
                    ext: selection
                        .videos
                        .first()
                        .map(|f| f.ext())
                        .unwrap_or_else(|| "mp4".to_string()),
                    uploader: details.author.clone().unwrap_or_default(),
                    duration_secs: details.duration_secs(),
                    resolution: String::new(),
                    format_id: String::new(),
                    playlist_index: pctx.index,
                    playlist_title: pctx.title.clone(),
                    playlist_id: pctx.id.clone(),
                    filepath: String::new(),
                    filename: String::new(),
                    epoch: chrono::Utc::now().timestamp() as u64,
                },
            )));
            let parent = match out_path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => PathBuf::from("."),
            };
            if let Some(p) = out_path.parent() {
                if !p.as_os_str().is_empty() {
                    std::fs::create_dir_all(p)?;
                }
            }
            let stem = out_path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "video".into());

            write_sidecars(
                it, dl, cli, &player, &details, &selection, &parent, &stem, video_id,
            )
            .await?;
            return Ok(DownloadOutcome::Skipped);
        }


        // Extracting audio never needs the video stream at all.
        if cli.extract_audio {
            let mut audio = match selection.audios.first() {
                Some(a) => a.clone(),
                None => formats::best_audio_only(&formats, cli.prefer_opus)?,
            };
            let mut attempt =
                extract_audio_only(dl, cli, &details, &audio, pctx, video_id).await;

            // A separate audio stream can be refused by googlevideo, or only
            // offered ciphered. A combined stream carries the same audio and
            // is usually served in full, so it is the second choice.
            if attempt.is_err() {
                if let Some(combined) = formats
                    .iter()
                    .filter(|f| f.is_combined() && f.url.is_some())
                    .max_by_key(|f| f.height())
                    .cloned()
                {
                    if !cli.quiet {
                        eprintln!(
                            "no usable audio-only stream; taking the audio from the combined stream instead"
                        );
                    }
                    audio = combined;
                    attempt = extract_audio_only(dl, cli, &details, &audio, pctx, video_id).await;
                }
            }

            match attempt {
                Ok(out_path) => {
                    if let Some(archive) = archive {
                        archive.record(video_id, &details.title)?;
                    }
                    if let Some(command) = &cli.exec {
                        let vars = TemplateVars {
                            title: details.title.clone(),
                            id: video_id.to_string(),
                            ext: cli.audio_format.clone(),
                            uploader: details.author.clone().unwrap_or_default(),
                            duration_secs: details.duration_secs(),
                            resolution: String::new(),
                            format_id: audio.itag.to_string(),
                            playlist_index: pctx.index,
                            playlist_title: pctx.title.clone(),
                            playlist_id: pctx.id.clone(),
                            filepath: out_path.to_string_lossy().to_string(),
                            filename: out_path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default(),
                            epoch: chrono::Utc::now().timestamp() as u64,
                        };
                        crate::exec::run(command, &vars, &out_path).await?;
                    }
                    let parent = out_path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| PathBuf::from("."));
                    let stem = out_path
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "audio".into());
                    write_sidecars(
                        it, dl, cli, &player, &details, &selection, &parent, &stem, video_id,
                    )
                    .await?;
                    return Ok(DownloadOutcome::Downloaded);
                }
                Err(Error::SignedUrl { status, itag }) if !use_tv => {
                    use_tv = true;
                    eprintln!(
                        "googlevideo refused format {itag} (HTTP {status}); \
                         retrying through the TV client"
                    );
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        match download_streams(it, dl, cli, &player, &details, &selection, pctx, video_id).await {
            Ok(outcome) => {
                if outcome == DownloadOutcome::Downloaded {
                    if let Some(archive) = archive {
                        archive.record(video_id, &details.title)?;
                    }
                }
                return Ok(outcome);
            }
            Err(Error::SignedUrl { status, itag }) => {
                if !use_tv {
                    use_tv = true;
                    eprintln!(
                        "googlevideo refused format {itag} (HTTP {status}); \
                         retrying through the TV client"
                    );
                    continue;
                }
                failed_formats.push(itag);
                if failed_formats.len() > MAX_FORMAT_FALLBACKS {
                    return Err(Error::other(format!(
                        "googlevideo refused every format it offered (HTTP {status})"
                    )));
                }
                eprintln!(
                    "googlevideo refused format {itag} (HTTP {status}); \
                     minting a new URL and trying another format"
                );
                // The half downloaded bytes belong to the refused format.
                remove_stale_parts(&details, pctx, cli);
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Download just the audio stream and convert it to the requested format.
async fn extract_audio_only(
    dl: &Downloader,
    cli: &Cli,
    details: &VideoDetails,
    audio: &Format,
    pctx: &PlaylistContext,
    video_id: &str,
) -> Result<PathBuf> {
    let vars = TemplateVars {
        title: details.title.clone(),
        id: video_id.to_string(),
        ext: cli.audio_format.clone(),
        uploader: details.author.clone().unwrap_or_default(),
        duration_secs: details.duration_secs(),
        resolution: String::new(),
        format_id: audio.itag.to_string(),
        playlist_index: pctx.index,
        playlist_title: pctx.title.clone(),
        playlist_id: pctx.id.clone(),
        epoch: chrono::Utc::now().timestamp() as u64,
        filepath: String::new(),
        filename: String::new(),
    };

    let out_path = apply_name_rules(
        PathBuf::from(output::sanitize_path(&output::render(&output_template(cli), &vars))),
        cli,
    );
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    // Leave existing files alone unless the user says otherwise.
    if cli.no_overwrites && !cli.force_overwrites && out_path.exists() {
        if !cli.quiet {
            eprintln!("Skipping {}: the file already exists", out_path.display());
        }
        return Ok(out_path);
    }
    let stem = out_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "audio".into());
    let parent = out_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let source_ext = audio.ext();
    let tmp = parent.join(format!("{stem}.f{}.{source_ext}", audio.itag));
    let url = audio
        .url
        .clone()
        .ok_or_else(|| Error::other("audio stream has no url"))?;

    let mp = MultiProgress::new();
    let bar = mp.add(mux_progress_bar(audio.size_bytes(), "audio"));
    dl.download(
        &url,
        &tmp,
        &bar,
        audio.size_bytes(),
        fragment_count(cli, audio.size_bytes()),
        audio.itag,
    )
    .await?;
    bar.finish_and_clear();

    // Already in the requested container? Then no conversion is needed.
    if source_ext == cli.audio_format {
        std::fs::rename(&tmp, &out_path)?;
    } else {
        let codec = match cli.audio_format.as_str() {
            "mp3" => "libmp3lame",
            "m4a" | "aac" => "aac",
            "opus" => "libopus",
            "flac" => "flac",
            "wav" => "pcm_s16le",
            other => other,
        };
        mux::extract_audio(&tmp, &out_path, codec, Some("192k")).await?;
        if !cli.keep_files {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    if !cli.quiet {
        eprintln!("Saved {}", out_path.display());
    }

    if cli.embed_thumbnail || cli.embed_metadata {
        let meta = Meta {
            title: details.title.clone(),
            artist: details.author.clone(),
            uploader: details.author.clone(),
            webpage_url: Some(format!("https://www.youtube.com/watch?v={video_id}")),
            duration: details.duration_secs(),
            ..Default::default()
        };
        let parent = out_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let stem = out_path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let thumbnail = if cli.embed_thumbnail {
            download_thumbnail(dl, details, &parent, &stem).await?
        } else {
            None
        };
        mux::embed(&out_path, &meta, thumbnail.as_deref(), None).await?;
        if let Some(path) = thumbnail {
            let _ = std::fs::remove_file(path);
        }
    }

    Ok(out_path)
}

// ---------------------------------------------------------------------------
// the actual download
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn download_streams(
    it: &InnerTube,
    dl: &Downloader,
    cli: &Cli,
    player: &PlayerResponse,
    details: &VideoDetails,
    selection: &formats::Selection,
    pctx: &PlaylistContext,
    video_id: &str,
) -> Result<DownloadOutcome> {
    // An audio-only selection (for example `-f 140`) needs no video at all.
    if selection.videos.is_empty() {
        let audio = selection
            .audios
            .first()
            .ok_or_else(|| Error::other("no stream selected"))?;
        let mut audio_cli = cli.clone();
        audio_cli.extract_audio = true;
        audio_cli.audio_format = audio.ext();
        let out_path = extract_audio_only(dl, &audio_cli, details, audio, pctx, video_id).await?;
        if let Some(command) = &cli.exec {
            let vars = TemplateVars {
                title: details.title.clone(),
                id: video_id.to_string(),
                ext: audio.ext(),
                uploader: details.author.clone().unwrap_or_default(),
                duration_secs: details.duration_secs(),
                resolution: String::new(),
                format_id: audio.itag.to_string(),
                playlist_index: pctx.index,
                playlist_title: pctx.title.clone(),
                playlist_id: pctx.id.clone(),
                filepath: out_path.to_string_lossy().to_string(),
                filename: out_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                epoch: chrono::Utc::now().timestamp() as u64,
            };
            crate::exec::run(command, &vars, &out_path).await?;
        }
        return Ok(DownloadOutcome::Downloaded);
    }

    let video = selection
        .videos
        .first()
        .ok_or_else(|| Error::other("no video stream selected"))?;

    let audio = selection.audios.first();

    let video_ext = video.ext();
    let audio_ext = audio.map(|a| a.ext()).unwrap_or_default();
    let final_ext = if cli.extract_audio {
        cli.audio_format.clone()
    } else if let Some(forced) = &cli.merge_output_format {
        // The user asked for a specific container.
        match forced.as_str() {
            "mp4" | "mkv" | "webm" => forced.clone(),
            other => {
                return Err(Error::other(format!(
                    "unsupported --merge-output-format `{other}` (mp4, mkv or webm)"
                )))
            }
        }
    } else if selection.needs_mux() {
        // Keep the container aligned with the codecs for stream copy. Opus in
        // an MP4 works but many players refuse it, so fall back to mkv.
        let audio_ok = audio_ext == "m4a" || audio_ext == "mp4" || audio_ext.is_empty();
        if video_ext == "mp4" && audio_ok {
            "mp4".into()
        } else if video_ext == "webm" && (audio_ext == "webm" || audio_ext.is_empty()) {
            "webm".into()
        } else {
            "mkv".into()
        }
    } else {
        video_ext.clone()
    };

    let vars = TemplateVars {
        title: details.title.clone(),
        id: video_id.to_string(),
        ext: final_ext.clone(),
        uploader: details.author.clone().unwrap_or_default(),
        duration_secs: details.duration_secs(),
        resolution: resolution_of(video),
        format_id: selection
            .videos
            .iter()
            .chain(selection.audios.iter())
            .map(|f| f.itag.to_string())
            .collect::<Vec<_>>()
            .join("+"),
        playlist_index: pctx.index,
        playlist_title: pctx.title.clone(),
        playlist_id: pctx.id.clone(),
        epoch: chrono::Utc::now().timestamp() as u64,
        filepath: String::new(),
        filename: String::new(),
    };

    let out_path = apply_name_rules(
        PathBuf::from(output::sanitize_path(&output::render(&output_template(cli), &vars))),
        cli,
    );
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    // Leave existing files alone unless the user says otherwise.
    let no_overwrites = cli.no_overwrites && !cli.force_overwrites;
    if no_overwrites && out_path.exists() {
        if !cli.quiet {
            eprintln!("Skipping {}: the file already exists", out_path.display());
        }
        return Ok(DownloadOutcome::Exists);
    }

    let stem = out_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "video".into());
    let parent = out_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let mp = MultiProgress::new();

    // ---- video and audio, at the same time -------------------------------
    let video_tmp = parent.join(format!("{stem}.f{}.{video_ext}", video.itag));
    let video_url = video
        .url
        .clone()
        .ok_or_else(|| Error::other("video stream has no url (signature cipher unsupported)"))?;

    let audio_plan = match audio {
        Some(a) => {
            let ext = a.ext();
            let tmp = parent.join(format!("{stem}.f{}.{ext}", a.itag));
            let url = a
                .url
                .clone()
                .ok_or_else(|| Error::other("audio stream has no url"))?;
            Some((a, url, tmp))
        }
        None => None,
    };

    let video_bar = mp.add(mux_progress_bar(video.size_bytes(), "video"));
    let audio_bar = audio_plan
        .as_ref()
        .map(|(a, _, _)| mp.add(mux_progress_bar(a.size_bytes(), "audio")));

    // The two streams do not depend on each other, so they are fetched at
    // the same time instead of one after the other.
    let video_task = dl.download(
        &video_url,
        &video_tmp,
        &video_bar,
        video.size_bytes(),
        fragment_count(cli, video.size_bytes()),
        video.itag,
    );
    let audio_task = async {
        match (&audio_plan, &audio_bar) {
            (Some((a, url, tmp)), Some(bar)) => {
                dl.download(
                    url,
                    tmp,
                    bar,
                    a.size_bytes(),
                    fragment_count(cli, a.size_bytes()),
                    a.itag,
                )
                .await
            }
            _ => Ok(0),
        }
    };

    let (video_result, audio_result) = tokio::join!(video_task, audio_task);
    video_result?;
    audio_result?;
    video_bar.finish_and_clear();
    if let Some(bar) = &audio_bar {
        bar.finish_and_clear();
    }

    let mut audio_tmp: Option<PathBuf> = None;
    if let Some((_, _, tmp)) = &audio_plan {
        audio_tmp = Some(tmp.clone());
    }

    // ---- combine ---------------------------------------------------------
    let meta = Meta {
        title: details.title.clone(),
        uploader: details.author.clone(),
        artist: details.author.clone(),
        description: details.short_description.clone(),
        webpage_url: Some(format!("https://www.youtube.com/watch?v={video_id}")),
        duration: details.duration_secs(),
    };

    if let Some(audio_path) = &audio_tmp {
        if cli.no_mux {
            // Keep the two streams separate, like yt-dlp's --no-mux.
            if !cli.quiet {
                eprintln!("Saved {}", video_tmp.display());
                eprintln!("Saved {}", audio_path.display());
            }
        } else {
            mux::merge(&video_tmp, audio_path, &out_path, &meta).await?;
            if !cli.keep_files {
                let _ = std::fs::remove_file(&video_tmp);
                let _ = std::fs::remove_file(audio_path);
            }
            if !cli.quiet {
                eprintln!("Saved {}", out_path.display());
            }
        }
    } else {
        std::fs::rename(&video_tmp, &out_path)?;
        if !cli.quiet {
            eprintln!("Saved {}", out_path.display());
        }
    }

    // ---- the commands ----------------------------------------------------
    if let Some(command) = &cli.exec {
        // With --no-mux there is no single output file: run the command for
        // each stream that was actually written.
        let targets: Vec<PathBuf> = if cli.no_mux {
            let mut v = vec![video_tmp.clone()];
            if let Some(a) = &audio_tmp {
                v.push(a.clone());
            }
            v
        } else {
            vec![out_path.clone()]
        };
        for target in targets {
            let mut vars = vars.clone();
            vars.filepath = target.to_string_lossy().to_string();
            vars.filename = target
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            crate::exec::run(command, &vars, &target).await?;
        }
    }

    write_sidecars(it, dl, cli, player, details, selection, &parent, &stem, video_id).await?;

    // ---- embedding -------------------------------------------------------
    if out_path.exists() && (cli.embed_thumbnail || cli.embed_metadata || cli.embed_subs) {
        let thumbnail = if cli.embed_thumbnail {
            download_thumbnail(dl, details, &parent, &stem).await?
        } else {
            None
        };
        let subtitle = if cli.embed_subs {
            let lang = cli.sub_lang.split(',').next().unwrap_or("en").trim();
            let path = parent.join(format!("{stem}.{lang}.{}", cli.sub_format));
            if path.exists() {
                Some(path)
            } else {
                None
            }
        } else {
            None
        };

        mux::embed(&out_path, &meta, thumbnail.as_deref(), subtitle.as_deref()).await?;
        if let Some(path) = thumbnail {
            let _ = std::fs::remove_file(path);
        }
        if !cli.quiet {
            eprintln!("Embedded into {}", out_path.display());
        }
    }

    Ok(DownloadOutcome::Downloaded)
}

/// Save the thumbnail next to the output, so it can be embedded.
async fn download_thumbnail(
    dl: &Downloader,
    details: &VideoDetails,
    parent: &Path,
    stem: &str,
) -> Result<Option<PathBuf>> {
    let Some(best) = details.thumbnail.as_ref().and_then(|t| t.best()) else {
        return Ok(None);
    };
    let bytes = dl.get_bytes(&best.url).await?;
    let path = parent.join(format!("{stem}.embed-thumb.jpg"));
    std::fs::write(&path, bytes)?;
    Ok(Some(path))
}

async fn write_subtitles(
    dl: &Downloader,
    cli: &Cli,
    player: &PlayerResponse,
    parent: &Path,
    stem: &str,
) -> Result<()> {
    let Some(tracklist) = player
        .captions
        .as_ref()
        .and_then(|c| c.player_captions_tracklist_renderer.as_ref())
    else {
        if !cli.quiet {
            eprintln!("no subtitles available");
        }
        return Ok(());
    };

    let wanted_langs: Vec<String> = cli
        .sub_lang
        .split(',')
        .map(|s| s.trim().to_string())
        .collect();

    // One file per language: a manual track wins over an automatic one.
    let mut chosen: Vec<(String, &CaptionTrack)> = Vec::new();
    for track in &tracklist.caption_tracks {
        let lang = track.language_code.clone().unwrap_or_default();
        let kind = track_kind(track);

        let wanted = match kind {
            TrackKind::Manual => cli.write_subs,
            TrackKind::Auto => cli.write_auto_subs,
            // The ANDROID client does not tell us whether a track was
            // uploaded or generated, so accept it for either flag.
            TrackKind::Unknown => cli.write_subs || cli.write_auto_subs,
        };
        if !wanted {
            continue;
        }
        if !wanted_langs.iter().any(|w| w == &lang || *w == "all") {
            continue;
        }

        match chosen.iter_mut().find(|(l, _)| *l == lang) {
            Some((_, existing)) => {
                // Prefer a manual track over an automatic one.
                if track_kind(existing) != TrackKind::Manual && kind == TrackKind::Manual {
                    *existing = track;
                }
            }
            None => chosen.push((lang, track)),
        }
    }

    for (lang, track) in chosen {
        let Some(url) = json3_url(&track.base_url) else {
            continue;
        };
        let body = dl.get_bytes(&url).await?;
        let text = String::from_utf8_lossy(&body);
        let cues = subtitles::parse_json3(&text)?;
        if cues.is_empty() {
            continue;
        }
        let path = parent.join(format!("{stem}.{lang}.{}", cli.sub_format));
        subtitles::write_cues(&cues, &path)?;
        if !cli.quiet {
            eprintln!("Saved {}", path.display());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackKind {
    Manual,
    Auto,
    Unknown,
}

/// Classify a subtitle track as manual, automatic, or unknown.
///
/// The ANDROID client omits the `kind` field, so fall back to looking for
/// the `caps=asr` marker in the track URL.
fn track_kind(track: &CaptionTrack) -> TrackKind {
    if track.kind.as_deref() == Some("asr") || track.base_url.contains("caps=asr") {
        TrackKind::Auto
    } else if track.kind.as_deref() == Some("asr") || track.vss_id.as_deref() == Some("manual") {
        TrackKind::Manual
    } else {
        TrackKind::Unknown
    }
}

/// Swap the timedtext format parameter for `json3`.
fn json3_url(base: &str) -> Option<String> {
    let mut url = ::url::Url::parse(base).ok()?;
    // Rebuild the query string, replacing any existing `fmt` with json3.
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .filter(|(k, _)| k != "fmt")
        .collect();
    url.set_query(None);
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in &pairs {
            q.append_pair(k, v);
        }
        q.append_pair("fmt", "json3");
    }
    Some(url.to_string())
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// The output template, with `-P/--paths` in front when it was given.
fn output_template(cli: &Cli) -> String {
    let Some(dir) = &cli.paths else {
        return cli.output.clone();
    };
    let dir = expand_tilde(dir);
    // A leading slash is absolute on every platform, even though Windows
    // does not consider "/x" absolute in `Path::is_absolute`.
    if cli.output.starts_with('/') || std::path::Path::new(&cli.output).is_absolute() {
        return cli.output.clone();
    }
    format!("{}/{}", dir.display(), cli.output)
}

/// Turn "~/x" into the real path.
fn expand_tilde(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    path.to_path_buf()
}

/// Apply the file name rules the user asked for.
fn apply_name_rules(path: PathBuf, cli: &Cli) -> PathBuf {
    if cli.trim_filenames.is_none() && !cli.restrict_filenames && !cli.windows_filenames {
        return path;
    }
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
        return path;
    };
    let new_name = crate::filenames::apply(
        &name,
        cli.trim_filenames,
        cli.restrict_filenames,
        cli.windows_filenames,
    );
    path.with_file_name(new_name)
}

/// List the subtitles a video has.
fn list_subtitles(player: &PlayerResponse) {
    let Some(tracklist) = player
        .captions
        .as_ref()
        .and_then(|c| c.player_captions_tracklist_renderer.as_ref())
    else {
        println!("No subtitles available");
        return;
    };

    println!("Available subtitles:");
    for track in &tracklist.caption_tracks {
        let language = track.language_code.clone().unwrap_or_default();
        let name = track.display_name();
        let kind = if track.kind.as_deref() == Some("asr") {
            "automatic"
        } else {
            "manual"
        };
        println!("  {language:<12} {name:<24} {kind}");
    }
}

/// When was the video uploaded?
async fn upload_date(it: &InnerTube, video_id: &str) -> Option<String> {
    let http = reqwest::Client::builder()
        .user_agent(it.user_agent())
        .build()
        .ok()?;
    let page = crate::innertube::web::fetch(&http, video_id).await.ok()?;
    if page.upload_date.is_empty() {
        None
    } else {
        Some(page.upload_date)
    }
}

/// Does the title match the filter?
///
/// The filter is a regular expression. A leading `!` inverts it.
fn title_matches(filter: &str, title: &str) -> bool {
    let (invert, pattern) = match filter.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, filter),
    };

    let matched = match regex::Regex::new(pattern) {
        Ok(re) => re.is_match(title),
        Err(e) => {
            eprintln!("warning: bad match filter `{filter}`: {e}");
            false
        }
    };
    if invert {
        !matched
    } else {
        matched
    }
}

/// Drop the formats that are outside the size limits.
fn filter_by_size(formats: Vec<Format>, cli: &Cli) -> Result<Vec<Format>> {
    let max = match &cli.max_filesize {
        Some(v) => Some(
            output::parse_size(v)
                .ok_or_else(|| Error::other(format!("bad --max-filesize value `{v}`")))?,
        ),
        None => None,
    };
    let min = match &cli.min_filesize {
        Some(v) => Some(
            output::parse_size(v)
                .ok_or_else(|| Error::other(format!("bad --min-filesize value `{v}`")))?,
        ),
        None => None,
    };
    if max.is_none() && min.is_none() {
        return Ok(formats);
    }

    let kept: Vec<Format> = formats
        .into_iter()
        .filter(|f| match f.size_bytes() {
            Some(size) => {
                max.map(|m| size <= m).unwrap_or(true) && min.map(|m| size >= m).unwrap_or(true)
            }
            // Formats without a known size are kept: the limit is about the
            // ones we can measure.
            None => true,
        })
        .collect();

    Ok(kept)
}

/// Print the requested fields. Returns true when something was printed.
fn print_fields(
    cli: &Cli,
    details: &VideoDetails,
    video_id: &str,
    pctx: &PlaylistContext,
    selection: &formats::Selection,
) -> bool {
    let chosen = selection
        .videos
        .first()
        .or_else(|| selection.audios.first());
    let vars = TemplateVars {
        title: details.title.clone(),
        id: video_id.to_string(),
        ext: chosen.map(|f| f.ext()).unwrap_or_default(),
        uploader: details.author.clone().unwrap_or_default(),
        duration_secs: details.duration_secs(),
        resolution: chosen.map(resolution_of).unwrap_or_default(),
        format_id: String::new(),
        playlist_index: pctx.index,
        playlist_title: pctx.title.clone(),
        playlist_id: pctx.id.clone(),
        epoch: chrono::Utc::now().timestamp() as u64,
        filepath: String::new(),
        filename: String::new(),
    };

    let mut printed = false;
    if cli.get_title {
        println!("{}", vars.title);
        printed = true;
    }
    if cli.get_id {
        println!("{video_id}");
        printed = true;
    }
    if cli.get_duration {
        println!("{}", details.duration_secs().unwrap_or(0));
        printed = true;
    }
    if cli.get_uploader {
        println!("{}", vars.uploader);
        printed = true;
    }
    if let Some(template) = &cli.print {
        println!("{}", output::render(template, &vars));
        printed = true;
    }

    // The same output, written to a file.
    if cli.print_to_file.len() == 2 {
        let template = &cli.print_to_file[0];
        let file = output::render(&cli.print_to_file[1], &vars);
        let text = output::render(template, &vars);
        let path = PathBuf::from(file);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let _ = std::fs::write(&path, format!("{text}\n"));
        printed = true;
    }

    printed
}

/// What happened to a video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadOutcome {
    /// The file was downloaded.
    Downloaded,
    /// The video was skipped (filter, archive, size limit).
    Skipped,
    /// The file was already there.
    Exists,
}

/// How many alternative formats to try when googlevideo refuses one.
const MAX_FORMAT_FALLBACKS: usize = 6;

/// Delete the partial files of formats that could not be downloaded.
///
/// They hold the bytes of a different format, so resuming them would
/// produce a corrupt file.
fn remove_stale_parts(details: &VideoDetails, pctx: &PlaylistContext, cli: &Cli) {
    let vars = TemplateVars {
        title: details.title.clone(),
        id: String::new(),
        ext: "mp4".to_string(),
        uploader: details.author.clone().unwrap_or_default(),
        duration_secs: details.duration_secs(),
        resolution: String::new(),
        format_id: String::new(),
        playlist_index: pctx.index,
        playlist_title: pctx.title.clone(),
        playlist_id: pctx.id.clone(),
        filepath: String::new(),
        filename: String::new(),
        epoch: 0,
    };
    let out_path = PathBuf::from(output::sanitize_path(&output::render(&output_template(cli), &vars)));
    let Some(stem) = out_path.file_stem().map(|s| s.to_string_lossy().to_string()) else {
        return;
    };
    let parent = match out_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };

    let Ok(entries) = std::fs::read_dir(&parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Only unfinished files of this very video: "<stem>.f<digits>.<ext>"
        // followed by ".part", ".segN" or nothing more. Matching on a bare
        // prefix would delete other videos whose titles start the same way,
        // or files that happen to contain ".f".
        if is_partial_of(&name, &stem) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Is this one of the temporary files of the video called `stem`?
fn is_partial_of(name: &str, stem: &str) -> bool {
    let Some(rest) = name.strip_prefix(stem) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(".f") else {
        return false;
    };
    // The format id: digits.
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    let rest = &rest[digits..];
    // Then the extension and the "still downloading" markers.
    rest.starts_with('.') && (rest.contains(".part") || rest.contains(".seg"))
}

/// How many byte-ranges to fetch in parallel for a stream of this size.
///
/// YouTube throttles a *single* connection to roughly 250 kB/s, but serves
/// parallel range requests at full speed. Splitting a large file into eight
/// ranges took 2 s where one connection took 213 s for the same bytes.
fn fragment_count(cli: &Cli, size: Option<u64>) -> usize {
    if cli.fragments > 0 {
        return cli.fragments;
    }
    // Auto: only bother with parallel ranges when there is enough to gain.
    match size {
        Some(s) if s >= 8 * 1024 * 1024 => 8,
        Some(s) if s >= 2 * 1024 * 1024 => 4,
        _ => 1,
    }
}

fn resolution_of(format: &Format) -> String {
    match (format.width, format.height) {
        (Some(w), Some(h)) => format!("{w}x{h}"),
        (_, Some(h)) => format!("{h}p"),
        _ => String::new(),
    }
}

fn mux_progress_bar(total: Option<u64>, label: &str) -> indicatif::ProgressBar {
    let bar = indicatif::ProgressBar::new(total.unwrap_or(0));
    bar.set_style(crate::download::progress_style());
    bar.set_message(label.to_string());
    bar
}

fn print_formats(formats: &[Format]) {
    println!(
        "{:<6} {:<5} {:<12} {:>4}  {:>10}  {:>10}  {:<14} {:<12}",
        "ID", "EXT", "RESOLUTION", "FPS", "SIZE", "TBR", "VCODEC", "ACODEC"
    );
    let mut sorted: Vec<&Format> = formats.iter().collect();
    sorted.sort_by(|a, b| {
        b.height()
            .cmp(&a.height())
            .then_with(|| b.tbr().cmp(&a.tbr()))
            .then_with(|| a.itag.cmp(&b.itag))
    });
    for f in sorted {
        let vcodec = f.vcodec().unwrap_or("-");
        let acodec = if f.has_video() && !f.has_audio() {
            "video only".to_string()
        } else if !f.has_video() {
            "audio only".to_string()
        } else {
            f.acodec().unwrap_or("-").to_string()
        };
        println!(
            "{:<6} {:<5} {:<12} {:>4}  {:>10}  {:>10}  {:<14} {:<12}",
            f.itag,
            f.ext(),
            if f.height() > 0 {
                resolution_of(f)
            } else {
                "audio only".to_string()
            },
            if f.fps() > 0 { f.fps() } else { 0 },
            f.size_str(),
            format!("{}kbps", f.tbr()),
            vcodec,
            acodec
        );
    }
}

fn build_info_json(
    player: &PlayerResponse,
    selection: &formats::Selection,
    video_id: &str,
) -> String {
    let details = player.video_details.clone().unwrap_or_default();
    let formats_json: Vec<serde_json::Value> = selection
        .videos
        .iter()
        .chain(selection.audios.iter())
        .map(|f| {
            json!({
                "format_id": f.itag.to_string(),
                "ext": f.ext(),
                "height": f.height(),
                "fps": f.fps(),
                "vcodec": f.vcodec(),
                "acodec": f.acodec(),
                "tbr": f.tbr(),
                "filesize": f.size_bytes(),
            })
        })
        .collect();

    let doc = json!({
        "id": video_id,
        "title": details.title,
        "uploader": details.author,
        "channel_id": details.channel_id,
        "description": details.short_description,
        "duration": details.duration_secs(),
        "view_count": details.view_count.as_ref().and_then(|v| v.parse::<u64>().ok()),
        "webpage_url": format!("https://www.youtube.com/watch?v={video_id}"),
        "extractor": "innertube:android",
        "selected_formats": formats_json,
    });
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into())
}

/// Helper for the caption track language list (used by --dump-json).
#[allow(dead_code)]
pub fn caption_languages(player: &PlayerResponse) -> Vec<String> {
    player
        .captions
        .as_ref()
        .and_then(|c| c.player_captions_tracklist_renderer.as_ref())
        .map(|t| {
            t.caption_tracks
                .iter()
                .map(|c: &CaptionTrack| c.language_code.clone().unwrap_or_default())
                .collect()
        })
        .unwrap_or_default()
}

/// Write the extra files that can accompany a video: the description,
/// comments, info JSON, thumbnail and subtitles.
///
/// These are independent of the media itself, so they are also written when
/// `--skip-download` is given (the way yt-dlp does it).
#[allow(clippy::too_many_arguments)]
async fn write_sidecars(
    it: &InnerTube,
    dl: &Downloader,
    cli: &Cli,
    player: &PlayerResponse,
    details: &VideoDetails,
    selection: &formats::Selection,
    parent: &Path,
    stem: &str,
    video_id: &str,
) -> Result<()> {
    // The sidecar files follow the same overwrite rules as the media.
    let no_overwrites = cli.no_overwrites && !cli.force_overwrites;

    if cli.write_description {
        let path = parent.join(format!("{stem}.description"));
        if !(no_overwrites && path.exists()) {
            let description = details.short_description.clone().unwrap_or_default();
            std::fs::write(&path, description)?;
            if !cli.quiet {
                eprintln!("Saved {}", path.display());
            }
        }
    }

    if cli.write_comments {
        match crate::comments::fetch(it, video_id).await {
            Ok(comments) if !comments.is_empty() => {
                let path = parent.join(format!("{stem}.comments.json"));
                std::fs::write(&path, crate::comments::to_json(&comments))?;
                if !cli.quiet {
                    eprintln!("Saved {}", path.display());
                }
            }
            Ok(_) => {
                if !cli.quiet {
                    eprintln!("YouTube did not return the comments for this video");
                }
            }
            Err(e) => {
                if !cli.quiet {
                    eprintln!("could not fetch the comments: {e}");
                }
            }
        }
    }

    if cli.write_info_json {
        let path = parent.join(format!("{stem}.info.json"));
        if !(no_overwrites && path.exists()) {
            std::fs::write(&path, build_info_json(player, selection, video_id))?;
            if !cli.quiet {
                eprintln!("Saved {}", path.display());
            }
        }
    }

    if cli.write_thumbnail {
        match details.thumbnail.as_ref().and_then(|t| t.best()) {
            Some(best) => {
                let bytes = dl.get_bytes(&best.url).await?;
                let ext = if best.url.contains("webp") { "webp" } else { "jpg" };
                let path = parent.join(format!("{stem}.{ext}"));
                if !(no_overwrites && path.exists()) {
                    std::fs::write(&path, bytes)?;
                    if !cli.quiet {
                        eprintln!("Saved {}", path.display());
                    }
                }
            }
            None => {
                if !cli.quiet {
                    eprintln!("this video has no thumbnail");
                }
            }
        }
    }

    if cli.write_subs || cli.write_auto_subs {
        write_subtitles(dl, cli, player, parent, stem).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn cli(args: &[&str]) -> Cli {
        let mut full = vec!["ytgrab", "https://example.com/watch?v=abc"];
        full.extend_from_slice(args);
        Cli::parse_from(full)
    }

    #[test]
    fn paths_prefix_the_output() {
        let c = cli(&["-P", "/tmp/out"]);
        assert_eq!(output_template(&c), "/tmp/out/%(title)s.%(ext)s");

        // An absolute template wins.
        let c = cli(&["-P", "/tmp/out", "-o", "/other/x.%(ext)s"]);
        assert_eq!(output_template(&c), "/other/x.%(ext)s");
    }

    #[test]
    fn a_tilde_is_expanded() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_tilde(Path::new("~/x")), home.join("x"));
        assert_eq!(expand_tilde(Path::new("/abs/x")), Path::new("/abs/x"));
    }

    #[test]
    fn the_filter_matches_the_title() {
        assert!(title_matches("Rick", "Rick Astley - Live"));
        assert!(!title_matches("Minecraft", "Rick Astley - Live"));
    }

    #[test]
    fn a_bang_inverts_the_filter() {
        assert!(title_matches("!Minecraft", "Rick Astley - Live"));
        assert!(!title_matches("!Rick", "Rick Astley - Live"));
    }

    #[test]
    fn a_broken_filter_matches_nothing() {
        assert!(!title_matches("[unclosed", "Never Gonna Give You Up"));
    }

    #[test]
    fn the_size_limits_drop_formats() {
        // The size comes from `content_length`.
        let format = Format {
            itag: 137,
            content_length: Some(80 * 1024 * 1024),
            ..Default::default()
        };

        let kept = filter_by_size(vec![format.clone()], &cli(&["--max-filesize", "50M"])).unwrap();
        assert!(kept.is_empty(), "80MB does not fit into 50MB");

        let kept = filter_by_size(vec![format.clone()], &cli(&["--min-filesize", "50M"])).unwrap();
        assert_eq!(kept.len(), 1);

        let kept = filter_by_size(vec![format], &cli(&[])).unwrap();
        assert_eq!(kept.len(), 1, "without limits nothing is dropped");
    }

    #[test]
    fn a_bad_size_is_an_error() {
        let result = filter_by_size(vec![], &cli(&["--max-filesize", "banana"]));
        assert!(result.is_err());
    }
}
