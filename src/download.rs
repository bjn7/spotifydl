use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use id3::{
    Frame, Tag, TagLike,
    frame::{
        Lyrics, Picture, PictureType, SynchronisedLyrics, SynchronisedLyricsType, TimestampFormat,
    },
};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use reqwest::header::{self, CONTENT_TYPE};
use serde::Deserialize;
use tokio::{
    fs::File,
    io::AsyncWriteExt,
    process::Command,
    sync::{Mutex, Semaphore, mpsc},
};

use crate::{Mode, api2::Track, utils::sanitize_filename};

pub async fn download_tracks(
    mode: Mode,
    audio_streams: Vec<(String, Track)>,
    semaphore: Arc<Semaphore>,
    ffmpeg: Arc<PathBuf>,
    output_dir: PathBuf,
) -> anyhow::Result<()> {
    let mp = Arc::new(Mutex::new(MultiProgress::new()));
    let client = reqwest::Client::new();
    let output_dir = Arc::new(output_dir);
    let mut handles = Vec::new();

    for (stream, track) in audio_streams {
        let semaphore = Arc::clone(&semaphore);
        let ffmpeg = Arc::clone(&ffmpeg);
        let mp = Arc::clone(&mp);
        let client = client.clone();
        let output_dir = Arc::clone(&output_dir);
        let mode = mode.clone();
        let handle = tokio::spawn(async move {
            let _permit = semaphore
                .acquire()
                .await
                .map_err(|_| anyhow::anyhow!("Download semaphore closed"))?;
            let artist_name = track
                .artists
                .first()
                .map(|a| a.name.as_str())
                .unwrap_or("Unknown Artist");
            let file_stem = sanitize_filename(&format!("{} - {}", track.name, artist_name));

            let pb = { mp.lock().await.add(ProgressBar::new(0)) };
            pb.set_style(ProgressStyle::with_template(
                "{msg:48} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({eta})",
            )?);
            pb.set_message(format!("{} - {}", track.name, artist_name));

            let res = client.head(&stream).send().await?.error_for_status()?;
            let total_size = res
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .ok_or_else(|| anyhow::anyhow!("Missing content-length"))?
                .to_str()?
                .parse::<u64>()?;

            if total_size == 0 {
                pb.finish_and_clear();
                mp.lock().await.remove(&pb);
                return Err(anyhow::anyhow!("Empty audio stream"));
            }

            pb.set_length(total_size);

            let chunk_size: u64 = 1024 * 512; // 512 KiB => 0.5mib
            let mut chunk_map: HashMap<u64, Vec<u8>> = HashMap::new();

            let (tx, mut rx) = mpsc::channel::<anyhow::Result<(u64, Vec<u8>)>>(16);
            let chunk_semaphore = Arc::new(Semaphore::new(6));
            let stream = Arc::new(stream);

            let mut start_byte: u64 = 0;
            while start_byte < total_size {
                let client = client.clone();
                let tx = tx.clone();
                let url = Arc::clone(&stream);
                let chunk_semaphore = Arc::clone(&chunk_semaphore);
                let end_byte = std::cmp::min(start_byte + chunk_size - 1, total_size - 1);
                let expected_len = end_byte - start_byte + 1;

                tokio::spawn(async move {
                    let result = async {
                        let _permit = chunk_semaphore
                            .acquire()
                            .await
                            .map_err(|_| anyhow::anyhow!("Chunk semaphore closed"))?;
                        let chunk_res = client
                            .get(url.as_str())
                            .header(header::RANGE, format!("bytes={start_byte}-{end_byte}"))
                            .send()
                            .await?
                            .error_for_status()?;
                        if start_byte > 0 && chunk_res.status() != reqwest::StatusCode::PARTIAL_CONTENT
                        {
                            return Err(anyhow::anyhow!(
                                "Server ignored Range header (HTTP {})",
                                chunk_res.status()
                            ));
                        }
                        let bytes = chunk_res.bytes().await?.to_vec();
                        if bytes.len() as u64 != expected_len {
                            return Err(anyhow::anyhow!(
                                "Unexpected chunk size: got {} bytes, expected {expected_len}",
                                bytes.len()
                            ));
                        }
                        anyhow::Ok((start_byte, bytes))
                    }
                    .await;

                    let _ = tx.send(result).await;
                });

                start_byte += chunk_size;
            }

            drop(tx);

            let mut ffmpeg_cmd = Command::new(ffmpeg.as_os_str())
                .arg("-i")
                .arg("pipe:0") // input from stdin
                .arg("-c:a")
                .arg("libmp3lame")
                .arg("-q:a")
                .arg("2")
                .arg("-write_id3v2")
                .arg("0")
                .arg("-f")
                .arg("mp3")
                .arg("pipe:1") // output to stdout
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()?;

            let mut ffmpeg_stdin = ffmpeg_cmd.stdin.take().expect("Failed to open stdin");
            let mut ffmpeg_stdout = ffmpeg_cmd.stdout.take().expect("Failed to open stdout");

            let track_path = output_dir.join(format!("{file_stem}.mp3"));
            let mut file = File::create(&track_path).await?;

            let copy_handle = tokio::spawn(async move {
                tokio::io::copy(&mut ffmpeg_stdout, &mut file).await?;
                file.flush().await?;
                anyhow::Ok(())
            });

            let mut next_offset: u64 = 0;

            let transfer_result: anyhow::Result<()> = async {
                while let Some(msg) = rx.recv().await {
                    let (start, chunk) = msg?;
                    pb.inc(chunk.len() as u64);
                    chunk_map.insert(start, chunk);

                    while let Some(data) = chunk_map.remove(&next_offset) {
                        ffmpeg_stdin.write_all(&data).await?;
                        next_offset += data.len() as u64;
                    }
                }

                if next_offset != total_size {
                    return Err(anyhow::anyhow!(
                        "Incomplete download: received {next_offset} of {total_size} bytes"
                    ));
                }

                ffmpeg_stdin.shutdown().await?;
                drop(ffmpeg_stdin);

                copy_handle
                    .await
                    .map_err(|e| anyhow::anyhow!("Output copy task panicked: {e}"))??;
                let status = ffmpeg_cmd.wait().await?;
                if !status.success() {
                    return Err(anyhow::anyhow!("ffmpeg exited with status: {status}"));
                }

                let mut id3_headers =
                    build_metadata(&client, mode, &track, &file_stem, &output_dir).await?;
                id3_headers.add_frame(id3::frame::ExtendedText {
                    description: "TotalBytes".into(),
                    value: total_size.to_string(),
                });
                let tag_path = track_path.clone();
                tokio::task::spawn_blocking(move || {
                    id3_headers.write_to_path(&tag_path, id3::Version::Id3v23)
                })
                .await
                .map_err(|e| anyhow::anyhow!("Metadata writer task panicked: {e}"))??;

                anyhow::Ok(())
            }
            .await;

            pb.finish_and_clear();
            {
                mp.lock().await.remove(&pb);
            }

            if transfer_result.is_err() {
                let _ = tokio::fs::remove_file(&track_path).await;
            }
            transfer_result
        });
        handles.push(handle);
    }

    let mut errors = Vec::new();

    for handle in handles {
        match handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => errors.push(e),
            Err(e) => errors.push(e.into()),
        }
    }
    if !errors.is_empty() {
        for err in &errors {
            eprintln!("Download error: {err:#}");
        }
        return Err(anyhow::anyhow!("{} downloads failed", errors.len()));
    }
    anyhow::Ok(())
}

async fn build_metadata(
    client: &reqwest::Client,
    mode: Mode,
    track: &Track,
    file_stem: &str,
    base_path: &Path,
) -> anyhow::Result<Tag> {
    let mut tag = Tag::new();
    let artist_name = track
        .artists
        .first()
        .map(|a| a.name.as_str())
        .unwrap_or("Unknown Artist");

    tag.set_title(&*track.name);
    tag.set_artist(
        &*track
            .artists
            .iter()
            .map(|a| &*a.name)
            .collect::<Vec<&str>>()
            .join("; "),
    );
    tag.add_frame(Frame::with_content(
        "TLEN",
        id3::Content::Text(track.duration_ms.to_string()),
    ));
    tag.set_album_artist(artist_name);
    tag.set_album(&*track.album_name);
    tag.set_track(track.track_number);

    let cover_url = track
        .image_url
        .as_deref()
        .unwrap_or("https://upload.wikimedia.org/wikipedia/commons/a/a3/Image-not-found.png");

    let image_response = client.get(cover_url).send().await?.error_for_status()?;
    let cover_mime_type = match image_response.headers().get(CONTENT_TYPE) {
        Some(header_value) => header_value.to_str()?.to_owned(),
        None => "image/jpeg".to_owned(), // fallback if header missing
    };
    let cover_bytes = image_response.bytes().await?.to_vec();
    if let Mode::Embedded | Mode::Both = mode {
        // Embed cover into MP3
        tag.add_frame(Picture {
            mime_type: cover_mime_type.clone(),
            data: cover_bytes.clone(),
            description: "Cover".to_string(),
            picture_type: PictureType::CoverFront,
        });
        tag.add_frame(id3::frame::ExtendedLink {
            description: "cover_front_cdn_img_url".into(),
            link: cover_url.into(),
        });
    }

    if let Mode::Separate | Mode::Both = mode {
        let extension = cover_mime_type
            .split('/')
            .nth(1)
            .unwrap_or("jpeg")
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or("jpeg"); // final fallback

        let cover_path = base_path.join(format!("{file_stem}.{extension}"));

        let mut cover_file = File::create(cover_path).await?;
        cover_file.write_all(&cover_bytes).await?;
    }

    for artist in &track.artists {
        tag.add_frame(id3::frame::ExtendedLink {
            description: artist.name.to_owned(),
            link: format!("https://open.spotify.com/artist/{}", artist.id),
        });
    }

    // todo!(): SWITCH TO SPOTIFY'S LYDICS.
    if let Ok(lyrics) = client
        .get("https://lrclib.net/api/get")
        .query(&[
            ("track_name", track.name.as_str()),
            ("artist_name", artist_name),
        ])
        .send()
        .await
        && lyrics.status().is_success()
        && let Ok(song) = lyrics.json::<LrclibResponse>().await
    {
        let (unsync, sync) = if song.plain_lyrics.is_some() && song.synced_lyrics.is_some() {
            (None, song.synced_lyrics) //if both exist prioritize synced lyrics
        } else {
            (song.plain_lyrics, None)
        };

        if let Some(plain_lyrics) = unsync {
            if let Mode::Separate | Mode::Both = mode {
                let lrc = format!("[00:00.00]{plain_lyrics}");
                let path = base_path.join(format!("{file_stem}.lrc"));
                let mut file = File::create(path).await?;
                file.write_all(lrc.as_bytes()).await?;
            }

            if let Mode::Embedded | Mode::Both = mode {
                tag.add_frame(Lyrics {
                    lang: "eng".to_string(),
                    description: "".to_string(),
                    text: plain_lyrics,
                });
            }
        }

        if let Some(lrc) = sync {
            if let Mode::Separate | Mode::Both = mode {
                let path = base_path.join(format!("{file_stem}.lrc"));
                let mut file = File::create(path).await?;
                file.write_all(lrc.as_bytes()).await?;
            }

            if let Mode::Embedded | Mode::Both = mode {
                let parsed = parse_lrc(&lrc);
                let content: Vec<(u32, String)> = parsed;
                tag.add_frame(SynchronisedLyrics {
                    lang: "eng".to_string(),
                    timestamp_format: TimestampFormat::Ms,
                    content_type: SynchronisedLyricsType::Lyrics,
                    description: "".to_string(),
                    content,
                });
            }
        }
    }
    anyhow::Ok(tag)
}

#[derive(Debug, Deserialize)]
struct LrclibResponse {
    #[serde(rename = "plainLyrics")]
    plain_lyrics: Option<String>,
    #[serde(rename = "syncedLyrics")]
    synced_lyrics: Option<String>,
}

fn parse_lrc(lrc: &str) -> Vec<(u32, String)> {
    let mut result = Vec::new();
    for line in lrc.lines() {
        let Some(open) = line.find('[') else {
            continue;
        };
        let Some(rel_close) = line[open + 1..].find(']') else {
            continue;
        };
        let time = &line[open + 1..open + 1 + rel_close];
        let text = line[open + 1 + rel_close + 1..].to_string();

        let Some((min_str, sec_part)) = time.split_once(':') else {
            continue;
        };
        let Ok(min) = min_str.parse::<u32>() else {
            continue;
        };

        let (sec_str, frac_str) = sec_part.split_once('.').unwrap_or((sec_part, ""));
        let Ok(sec) = sec_str.parse::<u32>() else {
            continue;
        };

        let ms: u32 = if frac_str.is_empty() {
            0
        } else if !frac_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        } else {
            match frac_str.len() {
                1 => frac_str.parse::<u32>().unwrap_or(0) * 100,
                2 => frac_str.parse::<u32>().unwrap_or(0) * 10,
                _ => frac_str[..3].parse::<u32>().unwrap_or(0),
            }
        };

        let timestamp = min * 60_000 + sec * 1_000 + ms;
        result.push((timestamp, text));
    }
    result
}
