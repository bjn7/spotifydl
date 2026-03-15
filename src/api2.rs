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
    ) -> anyhow::Result<Vec<Track>> {
        let client = Client::new();
        let resp = client
            .get(format!(
                "https://spclient.wg.spotify.com/playlist/v2/playlist/{playlist_id}",
            ))
            .header(ACCEPT, "application/json")
            .bearer_auth(self.0.get_access_token().await?)
            .send()
            .await?
            .json::<Playlist>()
            .await?;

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
        let access_token = Arc::new(self.0.get_access_token().await.unwrap().clone());
        let track_fut = track_ids.into_iter().map(|track_id| {
            let semaphore = Arc::clone(&semaphore);
            let access_token = Arc::clone(&access_token);
            tokio::spawn(async move {
                let _permit = semaphore.acquire().await.unwrap();
                let track_id = base62_to_hex(&track_id).unwrap();

                let track: Track = Client::new()
                    .get(format!(
                        "https://spclient.wg.spotify.com/metadata/4/track/{track_id}"
                    ))
                    .header(ACCEPT, "application/json")
                    .bearer_auth(access_token)
                    .send()
                    .await?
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
                Ok(Err(_)) => {
                    eprintln!("{}", "Failed to fetch track, skipping...".red());
                    None
                }
                Err(_) => {
                    eprintln!("{}", "A task panicked while fetching a track.".red());
                    None
                }
            })
            .collect::<Vec<_>>();
        Ok(tracks)
    }

    pub async fn get_track(&mut self, track_id: &str) -> anyhow::Result<Track> {
        let client = Client::new();
        let track_id = base62_to_hex(track_id).unwrap();
        let url = format!("https://spclient.wg.spotify.com/metadata/4/track/{track_id}",);

        Ok(client
            .get(&url)
            .header(ACCEPT, "application/json")
            .bearer_auth(self.0.get_access_token().await?)
            .send()
            .await?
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
                    id: hex_to_base62(&a.gid).unwrap(),
                    name: a.name,
                })
                .collect(),
            album_name: value.album.name,
            image_url: Api::select_image(&value.album.cover_group.image),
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
    pub contents: Contents,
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
    pub artist: Vec<Artist>,
    pub number: u32,
    pub duration: u32,
    #[serde(default)]
    pub explicit: bool,
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub struct Album {
    pub gid: String,
    pub name: String,
    pub artist: Vec<Artist>,
    pub label: String,
    pub date: Date,
    pub cover_group: CoverGroup,
}

#[derive(Debug, Deserialize)]
pub struct Artist {
    pub gid: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct Date {
    pub year: u32,
    pub month: u32,
    pub day: u32,
}

#[derive(Debug, Deserialize)]
pub struct CoverGroup {
    pub image: Vec<Image>,
}

#[derive(Debug, Deserialize)]
pub struct Image {
    pub file_id: String,
    pub width: u32,
}
