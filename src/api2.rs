#![allow(unused)]

use std::sync::Arc;

use colored::Colorize;
use futures::future::join_all;
use reqwest::{Client, header::ACCEPT};
use serde::Deserialize;
use tokio::sync::Semaphore;

use crate::{
    oauth::InternalOauth,
    utils::{base62_to_hex, hex_to_base62},
};

#[derive(Debug)]
pub struct Track {
    pub name: String,
    pub id: String,
    pub artists: Vec<SpotifyArtist>,
    pub album_name: String,
    pub image_url: Option<String>,
    pub duration_ms: u32,
    pub track_number: u32,
    pub explicit: bool,
}

#[derive(Debug, Deserialize)]
pub struct SpotifyArtist {
    pub id: String,
    pub name: String,
}

pub struct Api(InternalOauth);
impl Api {
    pub async fn new_from_oauth() -> anyhow::Result<Self> {
        let oauth_instance = InternalOauth::initialize().await?;
        Ok(Self(oauth_instance))
    }

    fn select_image(images: &[Image]) -> Option<String> {
        // Select the image closest to width 300
        images
            .iter()
            .min_by_key(|img| (img.width as i32 - 300).abs())
            .map(|img| format!("https://i.scdn.co/image/{}", img.file_id.clone()))
    }

    pub async fn get_playlist(
        &mut self,
        playlist_id: &str,
        semaphore: Arc<Semaphore>,
    ) -> anyhow::Result<(String, Vec<Track>)> {
        let client = Client::new();
        let resp = client
            .get(format!(
                "https://spclient.wg.spotify.com/playlist/v2/playlist/{playlist_id}",
            ))
            .header(ACCEPT, "application/json")
            .bearer_auth(self.0.get_access_token().await?)
            .send()
            .await?
            .error_for_status()?
            .json::<Playlist>()
            .await?;

        let playlist_name = resp
            .attributes
            .and_then(|attrs| attrs.name)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| playlist_id.to_string());

        let track_ids = resp
            .contents
            .items
            .into_iter()
            .filter_map(|track| {
                track
                    .uri
                    .strip_prefix("spotify:track:")
                    .map(|i| i.to_string())
            })
            .collect::<Vec<_>>();

        // A token is valid for an hour so, it shouldn't go expire in the middle of fetching metadata
        let access_token = Arc::new(self.0.get_access_token().await?.clone());
        let track_fut = track_ids.into_iter().map(|track_id| {
            let client = client.clone();
            let semaphore = Arc::clone(&semaphore);
            let access_token = Arc::clone(&access_token);
            tokio::spawn(async move {
                let _permit = semaphore
                    .acquire()
                    .await
                    .map_err(|_| anyhow::anyhow!("Semaphore closed"))?;
                let track_id = base62_to_hex(&track_id)?;

                let track: Track = client
                    .get(format!(
                        "https://spclient.wg.spotify.com/metadata/4/track/{track_id}"
                    ))
                    .header(ACCEPT, "application/json")
                    .bearer_auth(access_token.as_str())
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<ResponseTrack>()
                    .await?
                    .into();
                anyhow::Ok(track)
            })
        });

        let tracks = join_all(track_fut)
            .await
            .into_iter()
            .filter_map(|handle_result| match handle_result {
                Ok(Ok(track)) => Some(track),
                Ok(Err(e)) => {
                    eprintln!("{} ({e})", "Failed to fetch track, skipping...".red());
                    None
                }
                Err(_) => {
                    eprintln!("{}", "A task panicked while fetching a track.".red());
                    None
                }
            })
            .collect::<Vec<_>>();
        Ok((playlist_name, tracks))
    }

    pub async fn get_track(&mut self, track_id: &str) -> anyhow::Result<Track> {
        let client = Client::new();
        let track_id = base62_to_hex(track_id)?;
        let url = format!("https://spclient.wg.spotify.com/metadata/4/track/{track_id}",);

        Ok(client
            .get(&url)
            .header(ACCEPT, "application/json")
            .bearer_auth(self.0.get_access_token().await?)
            .send()
            .await?
            .error_for_status()?
            .json::<ResponseTrack>()
            .await?
            .into())
    }
}

impl From<ResponseTrack> for Track {
    fn from(value: ResponseTrack) -> Self {
        Track {
            name: value.name,
            id: value.gid,
            artists: value
                .artist
                .into_iter()
                .map(|a| SpotifyArtist {
                    id: hex_to_base62(&a.gid).unwrap_or_default(),
                    name: a.name,
                })
                .collect(),
            album_name: value.album.name,
            image_url: value
                .album
                .cover_group
                .as_ref()
                .and_then(|cg| Api::select_image(&cg.image)),
            duration_ms: value.duration,
            track_number: value.number,
            explicit: value.explicit,
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub struct Playlist {
    pub length: u32,
    #[serde(default)]
    pub attributes: Option<PlaylistAttributes>,
    pub contents: Contents,
}

#[derive(Debug, Deserialize)]
pub struct PlaylistAttributes {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub struct Contents {
    pub pos: u32,
    pub truncated: bool,
    pub items: Vec<Item>,
}

#[derive(Debug, Deserialize)]
pub struct Item {
    pub uri: String,
    // pub attributes: Attributes,
}

#[derive(Debug, Deserialize)]
pub struct ResponseTrack {
    pub gid: String,
    pub name: String,
    pub album: Album,
    #[serde(default)]
    pub artist: Vec<Artist>,
    #[serde(default)]
    pub number: u32,
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub explicit: bool,
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub struct Album {
    pub gid: String,
    pub name: String,
    #[serde(default)]
    pub artist: Vec<Artist>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub date: Option<Date>,
    #[serde(default)]
    pub cover_group: Option<CoverGroup>,
}

#[derive(Debug, Deserialize)]
pub struct Artist {
    pub gid: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Date {
    pub year: u32,
    pub month: u32,
    pub day: u32,
}

#[derive(Debug, Deserialize)]
pub struct CoverGroup {
    #[serde(default)]
    pub image: Vec<Image>,
}

#[derive(Debug, Deserialize)]
pub struct Image {
    pub file_id: String,
    #[serde(default)]
    pub width: u32,
}
