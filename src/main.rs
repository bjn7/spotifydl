mod api2;
mod download;
mod oauth;
mod totp;
mod utils;
use crate::utils::{build_search_query, get_base_dir, sanitize_filename};
use crate::{api2::Api, download::download_tracks};
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use std::{env, path::PathBuf, process::ExitCode, sync::Arc, time::Duration};
use tokio::{process::Command, sync::Semaphore};
use which::which;

#[derive(Clone)]
enum Mode {
    Separate,
    Embedded,
    Both,
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut args = env::args().skip(1);

    let Some(mode) = args.next() else {
        no_args();
        return ExitCode::FAILURE;
    };

    let Some(link) = args.next() else {
        no_args();
        return ExitCode::FAILURE;
    };

    let mode = match mode.as_str() {
        "separate" => Mode::Separate,
        "embedded" => Mode::Embedded,
        "both" => Mode::Both,
        _ => {
            eprintln!("Invalid mode: {mode}");
            no_args();
            return ExitCode::FAILURE;
        }
    };

    let Ok(ffmpeg): Result<Arc<PathBuf>, _> = which("ffmpeg").map(Arc::from) else {
        eprintln!("Dependency \"ffmpeg\" not found");
        return ExitCode::FAILURE;
    };

    let Ok(ytdlp): Result<Arc<PathBuf>, _> = which("yt-dlp").map(Arc::from) else {
        eprintln!("Dependency \"yt-dlp\" not found");
        return ExitCode::FAILURE;
    };

    let mut spotify_api = match Api::new_from_oauth().await {
        Ok(api) => api,
        Err(e) => {
            eprintln!("Failed to initialize Spotify API: {e}");
            return ExitCode::FAILURE;
        }
    };

    let spinner = ProgressBar::new_spinner();
    spinner.enable_steady_tick(Duration::from_millis(100));
    spinner.set_style(
        ProgressStyle::default_spinner()
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
            .template("{spinner:.yellow} {msg}")
            .unwrap(),
    );

    let (output_dir, tracks) = if let Some(pos) = link.find("/playlist/") {
        let playlist_id = link[pos + "/playlist/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>();
        if playlist_id.is_empty() {
            spinner.finish_and_clear();
            eprintln!("Invalid playlist link: missing playlist ID.");
            return ExitCode::FAILURE;
        }
        spinner.set_message("Resolving playlist tracks".yellow().to_string());
        let fetching_permit = Arc::new(Semaphore::new(20));
        match spotify_api
            .get_playlist(&playlist_id, fetching_permit)
            .await
        {
            Ok((playlist_name, tracks)) => {
                let dir = get_base_dir().join(sanitize_filename(&playlist_name));
                (dir, tracks)
            }
            Err(e) => {
                spinner.finish_and_clear();
                eprintln!(
                    "Failed to get tracks from playlist: {}. Is the playlist public?",
                    e
                );
                return ExitCode::FAILURE;
            }
        }
    } else if let Some(pos) = link.find("/track/") {
        let track_id = link[pos + "/track/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>();
        if track_id.is_empty() {
            spinner.finish_and_clear();
            eprintln!("Invalid track link: missing track ID.");
            return ExitCode::FAILURE;
        }

        spinner.set_message("Resolving tracks".yellow().to_string());
        match spotify_api.get_track(&track_id).await {
            Ok(tracks) => (get_base_dir(), vec![tracks]),
            Err(e) => {
                spinner.finish_and_clear();
                eprintln!("Failed to get track : {}.", e);
                return ExitCode::FAILURE;
            }
        }
    } else {
        spinner.finish_and_clear();
        eprintln!("Could you check your link again? It is probably *WRONG*.");
        return ExitCode::FAILURE;
    };

    if tracks.is_empty() {
        spinner.finish_and_clear();
        eprintln!("No tracks found.");
        return ExitCode::FAILURE;
    }

    if let Err(e) = tokio::fs::create_dir_all(&output_dir).await {
        spinner.finish_and_clear();
        eprintln!(
            "Failed to create output directory \"{}\": {e}",
            output_dir.display()
        );
        return ExitCode::FAILURE;
    }

    spinner.set_message(
        "Fetching the track's highest-quality audio stream"
            .yellow()
            .to_string(),
    );

    let semaphore = Arc::new(Semaphore::new(10)); //limiting aggressive fetching

    let auto_stream_fut = tracks.into_iter().map(|track| {
        let ytdlp = Arc::clone(&ytdlp);
        let semaphore = Arc::clone(&semaphore);
        tokio::spawn(async move {
            let _permit = match semaphore.acquire().await {
                Ok(permit) => permit,
                Err(_) => return (None, track),
            };
            let search_query = build_search_query(&track);
            let output = match Command::new(ytdlp.as_os_str())
                .args(["-f", "ba", "--skip-download", "-g"])
                .arg(search_query)
                .output()
                .await
            {
                Ok(output) => output,
                Err(e) => {
                    eprintln!("Failed to spawn yt-dlp: {e}");
                    return (None, track);
                }
            };

            if !output.status.success() {
                #[cfg(debug_assertions)]
                eprintln!("yt-dlp failed: {}", String::from_utf8_lossy(&output.stderr));

                return (None, track);
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let url = stdout
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_string);
            (url, track)
        })
    });

    let results = futures::future::join_all(auto_stream_fut).await;
    spinner.finish_and_clear();

    let audio_streams = results
        .into_iter()
        .filter_map(|handle_result| match handle_result {
            Ok((Some(stream), track)) => Some((stream, track)),
            Ok((None, track)) => {
                let artist = track
                    .artists
                    .first()
                    .map(|a| a.name.as_str())
                    .unwrap_or("Unknown Artist");
                eprintln!(
                    "Failed to get audio stream url for track: \"{}\" by \"{}\"",
                    track.name, artist
                );
                None
            }
            Err(_) => {
                eprintln!("{}", "A task panicked while fetching a track.".red());
                None
            }
        })
        .collect::<Vec<_>>();

    if audio_streams.is_empty() {
        eprintln!("No audio streams found to download.");
        return ExitCode::FAILURE;
    }

    let semaphore = Arc::new(Semaphore::new(3)); //downloads are permited concurrently.
    if let Err(e) = download_tracks(mode, audio_streams, semaphore, ffmpeg, output_dir).await {
        eprintln!("Failed to download tracks: {e}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn no_args() {
    println!("{}", "Usage:".bright_yellow());
    println!(
        "\t{} {}",
        "spotifydl".bright_cyan(),
        "<mode> <spotify-link>".bright_green()
    );
    println!();

    println!("{}", "Modes:".bright_yellow());
    println!(
        "\t{}  -> download song, cover and lyrics separately",
        "separate".bright_red(),
    );
    println!(
        "\t{}  -> embed cover + lyrics into mp3",
        "embedded".bright_red(),
    );
    println!("\t{}      -> separate + embedded", "both".bright_red(),);
    println!();

    println!("{}", "Example:".bright_yellow());
    println!(
        "\t{} {} {}",
        "spotifydl".bright_cyan(),
        "separate".bright_red(),
        "https://open.spotify.com/track/2KUmkYMFnsiVPCOGx1gefj".bright_green()
    );
    println!(
        "\t{} {} {}",
        "spotifydl".bright_cyan(),
        "embedded".bright_red(),
        "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M".bright_green()
    );
}
