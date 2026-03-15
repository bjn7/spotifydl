use std::{collections::HashMap, path::PathBuf, sync::Arc};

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

use crate::{Mode, api2::Track, utils::get_base_dir};

pub async fn download_tracks(
    mode: Mode,
    audio_streams: Vec<(String, Track)>,
    semaphore: Arc<Semaphore>,
    ffmpeg: Arc<PathBuf>,
) -> anyhow::Result<()> {
    let mp = Arc::new(Mutex::new(MultiProgress::new()));
    let mut handles = Vec::new();

    for (stream, track) in audio_streams {
        let semaphore = Arc::clone(&semaphore);
        let ffmpeg = Arc::clone(&ffmpeg);
        let mp = Arc::clone(&mp);
        let mode = mode.clone();
        let handle = tokio::spawn(async move {
            let _permit = semaphore.acquire().await.unwrap();
            let pb = { mp.lock().await.add(ProgressBar::new(0)) };
            pb.set_style(ProgressStyle::with_template(
                "{msg:48} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({eta})",
            )?);
            pb.set_message(format!("{} - {}", track.name, track.artists[0].name));
            let client = reqwest::Client::new();
            let res = client.head(&stream).send().await?;
            let total_size = res
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .ok_or_else(|| anyhow::anyhow!("Missing content-length"))?
                .to_str()?
                .parse::<u64>()?;

            pb.set_length(total_size);

            let chunk_size: usize = 1024 * 512; // 512 KiB => 0.5mib
            let mut chunk_map: HashMap<usize, Vec<u8>> = HashMap::new();

            let (tx, mut rx) = mpsc::channel::<(usize, Vec<u8>)>(16);
            let stream = Arc::new(stream);

            for start_byte in (0..total_size).step_by(chunk_size) {
                let client = client.clone();
                let tx = tx.clone();
                let url = Arc::clone(&stream);

                let end_byte = std::cmp::min(
                    start_byte as usize + chunk_size - 1,
                    total_size as usize - 1,
                );

                tokio::spawn(async move {
                    let chunk_res = client
                        .get(url.as_str())
                        .header(header::RANGE, format!("bytes={}-{}", start_byte, end_byte))
                        .send()
                        .await?;
                    let bytes = chunk_res.bytes().await?.to_vec();
                    tx.send((start_byte as usize, bytes)).await?;
                    anyhow::Ok(())
                });
            }

            drop(tx);

            let mut ffmpeg = Command::new(ffmpeg.as_os_str())
                .arg("-i")
                .arg("pipe:0") // input from stdin
                .arg("-c:a")
                .arg("libmp3lame")
                .arg("-q:a")
                .arg("2")
                .arg("-f")
                .arg("mp3")
                .arg("pipe:1") // output to stdout
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()?;

            let mut ffmpeg_stdin = ffmpeg.stdin.take().expect("Failed to open stdin");
            let mut ffmpeg_stdout = ffmpeg.stdout.take().expect("Failed to open stdin");

            let track_path =
                get_base_dir().join(format!("{} - {}.mp3", track.name, track.artists[0].name));
            let mut file = File::create(&track_path).await?;
            let mut id3_headers = build_metadata(mode, &track).await.unwrap();
            id3_headers.add_frame(id3::frame::ExtendedText {
                description: "TotalBytes".into(),
                value: total_size.to_string(),
            });
            let mut id3_bytes = Vec::new();
            id3_headers.write_to(&mut id3_bytes, id3::Version::Id3v23)?;
            file.write_all(&id3_bytes).await?;

            tokio::spawn(async move {
                tokio::io::copy(&mut ffmpeg_stdout, &mut file).await.ok();
            });

            let mut next_offset = 0usize;

            while let Some((start, chunk)) = rx.recv().await {
                pb.inc(chunk.len() as u64);
                chunk_map.insert(start, chunk);

                while let Some(data) = chunk_map.remove(&next_offset) {
                    ffmpeg_stdin.write_all(&data).await?;
                    next_offset += data.len();
                }
            }
            ffmpeg_stdin.shutdown().await?;
            pb.finish_and_clear();
            {
                mp.lock().await.remove(&pb);
            }
            anyhow::Ok(())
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
        return Err(anyhow::anyhow!("{} downloads failed", errors.len()));
    }
    anyhow::Ok(())
}

async fn build_metadata(mode: Mode, track: &Track) -> anyhow::Result<Tag> {
    let mut tag = Tag::new();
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
    tag.set_album_artist(&*track.artists[0].name);
    tag.set_album(&*track.album_name);
    tag.set_track(track.track_number);

    let cover_url = track
        .image_url
        .as_deref()
        .unwrap_or("https://upload.wikimedia.org/wikipedia/commons/a/a3/Image-not-found.png");

    let image_response = reqwest::get(cover_url).await?;
    let cover_mime_type = match image_response.headers().get(CONTENT_TYPE) {
        Some(header_value) => header_value.to_str()?.to_owned(),
        None => "image/jpeg".to_owned(), // fallback if header missing
    };
    let cover_bytes = image_response.bytes().await?.to_vec();
    let base_path = get_base_dir();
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

        let cover_path = base_path.join(format!(
            "{} - {}.{}",
            track.name, track.artists[0].name, extension
        ));

        let mut cover_file = File::create(cover_path).await.unwrap();
        cover_file.write_all(&cover_bytes).await.unwrap();
    }

    for artist in &track.artists {
        tag.add_frame(id3::frame::ExtendedLink {
            description: artist.name.to_owned(),
            link: format!("https://open.spotify.com/artist/{}", artist.id),
        });
    }

    // todo!(): SWITCH TO SPOTIFY'S LYDICS.
    if let Ok(lyrics) = reqwest::get(format!(
        "https://lrclib.net/api/get?track_name={}&artist_name={}",
        track.name, track.artists[0].name
    ))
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
                let path =
                    base_path.join(format!("{} - {}.lrc", track.name, track.artists[0].name));
                let mut file = File::create(path).await.unwrap();
                file.write_all(lrc.as_bytes()).await.unwrap();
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
                let path =
                    base_path.join(format!("{} - {}.lrc", track.name, track.artists[0].name));
                let mut file = File::create(path).await.unwrap();
                file.write_all(lrc.as_bytes()).await.unwrap();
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
        // let line = line.trim_start_matches('\u{feff}');
        let start = line.find('[').unwrap_or(0) + 1;
        if let Some(end) = line.find(']') {
            let time = &line[start..end];
            let text = line[end + 1..].to_string();

            let parts: Vec<&str> = time.split(':').collect();
            if parts.len() == 2 {
                let min: u32 = parts[0].parse().unwrap_or(0);
                let sec_parts: Vec<&str> = parts[1].split('.').collect();

                let sec: u32 = sec_parts[0].parse().unwrap_or(0);
                let ms: u32 = sec_parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);

                let timestamp = min * 60000 + sec * 1000 + ms * 10;

                result.push((timestamp, text));
            }
        }
    }
    result
}
