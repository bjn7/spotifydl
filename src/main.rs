mod api2;
mod download;
mod oauth;
mod totp;
mod utils;
use crate::utils::build_search_query;
use crate::{api2::Api, download::download_tracks};
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use std::{env, path::PathBuf, sync::Arc, time::Duration};
use tokio::{process::Command, sync::Semaphore};
use which::which;

#[derive(Clone)]
enum Mode {
    Separate,
    Embedded,
    Both,
}

#[tokio::main]
async fn main() {
    let mut spotify_api = Api::new_from_oauth()
        .await
        .expect("Failed to initialize Spotify API");

    let mut args = env::args().skip(1);

    let Some(mode) = args.next() else {
        no_args();
        return;
    };

    let Some(link) = args.next() else {
        no_args();
        return;
    };

    let mode = match mode.as_str() {
        "separate" => Mode::Separate,
        "embedded" => Mode::Embedded,
        "both" => Mode::Both,
        _ => {
            eprintln!("Invalid mode: {mode}");
            no_args();
            return;
        }
    };

    let Ok(ffmepg): Result<Arc<PathBuf>, _> = which("ffmpeg").map(Arc::from) else {
        eprintln!("Dependency \"ffmpeg\" not found");
        return;
    };

    let Ok(ytdlp): Result<Arc<PathBuf>, _> = which("yt-dlp").map(Arc::from) else {
        eprintln!("Dependency \"yt-dlp\" not found");
        return;
    };

    let spinner = ProgressBar::new_spinner();
    spinner.enable_steady_tick(Duration::from_millis(100));
    spinner.set_style(
        ProgressStyle::default_spinner()
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏")
            .template("{spinner:.yellow} {msg}")
            .unwrap(),
    );

    let tracks = if let Some(pos) = link.find("/playlist/") {
        let playlist_id = link[pos + "/playlist/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>();
        let fetching_permit = Arc::new(Semaphore::new(20));
        match spotify_api
            .get_playlist(&playlist_id, fetching_permit)
            .await
        {
            Ok(tracks) => tracks,
            Err(e) => {
                spinner.finish_and_clear();
                eprintln!(
                    "Failed to get tracks from playlist: {}. Is the playlist public?",
                    e
                );
                return;
            }
        }
    } else if let Some(pos) = link.find("/track/") {
        let track_id = link[pos + "/track/".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>();

        spinner.set_message("Resolving tracks".yellow().to_string());
        match spotify_api.get_track(&track_id).await {
            Ok(tracks) => vec![tracks],
            Err(e) => {
                spinner.finish_and_clear();
                eprintln!("Failed to get track : {}.", e);
                return;
            }
        }
    } else {
        spinner.finish_and_clear();
        eprintln!("Could you check your link again? It is probably *WRONG*.");
        return;
    };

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
            let _permit = semaphore.acquire().await.unwrap();
            let search_query = build_search_query(&track);
            let output = Command::new(ytdlp.as_os_str())
                .args(["-f", "ba", "--skip-download", "-g"])
                .arg(search_query)
                .output()
                .await
                .expect("Failed to spawn yt-dlp");

            if !output.status.success() {
                #[cfg(debug_assertions)]
                eprintln!("yt-dlp failed: {}", String::from_utf8_lossy(&output.stderr));

                return (None, track);
            }
            (
                Some(String::from_utf8_lossy(&output.stdout).trim().to_string()),
                track,
            )
        })
    });

    let audio_streams = futures::future::join_all(auto_stream_fut)
        .await
        .into_iter()
        .filter_map(|handle_result| {
            spinner.finish_and_clear();

            match handle_result {
                Ok((Some(stream), track)) => Some((stream, track)),
                Ok((None, track)) => {
                    eprintln!(
                        "Failed to get audio stream url for track: \"{}\" by \"{}\"",
                        track.name, track.artists[0].name
                    );
                    None
                }
                Err(_) => {
                    eprintln!("{}", "A task panicked while fetching a track.".red());
                    None
                }
            }
        })
        .collect::<Vec<_>>();

    let semaphore = Arc::new(Semaphore::new(3)); //downloads are permited concurrently.
    let Ok(()) = download_tracks(mode, audio_streams, semaphore, ffmepg).await else {
        eprintln!("Failed to get tracks");
        return;
    };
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
