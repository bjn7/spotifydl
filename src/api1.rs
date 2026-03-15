use reqwest::Client;
use serde::Deserialize;

use crate::oauth::{Oauth, InternalOauth};

const BASE: &str = "https://api.spotify.com/v1";

#[derive(Debug)]
pub struct Track {
    pub name: String,
    pub id: String,
    pub artists: Vec<SpotifyArtist>,
    pub album_name: String,
    pub image_url: Option<String>,
    pub duration_ms: u32,
    pub spotify_url: String,
    pub track_number: u32,
    pub explicit: bool,
}

#[derive(Debug, Deserialize)]
struct PlaylistTracks {
    items: Vec<PlaylistItem>,
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlaylistItem {
    track: SpotifyTrack,
}

#[derive(Debug, Deserialize)]
struct SpotifyTrack {
    id: String,
    name: String,
    artists: Vec<SpotifyArtist>,
    album: SpotifyAlbum,
    duration_ms: u32,
    track_number: u32,
    explicit: bool,
    external_urls: ExternalUrls,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SpotifyArtist {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
struct SpotifyAlbum {
    name: String,
    images: Vec<Image>,
}

#[derive(Debug, Deserialize)]
struct Image {
    url: String,
    width: u32,
}

#[derive(Debug, Deserialize)]
struct ExternalUrls {
    spotify: String,
}

pub struct Api(Oauth);

impl Api {
    pub async fn new_from_oauth() -> anyhow::Result<Self> {
        let oauth_instance = Oauth::initialize().await?;
        Ok(Self(oauth_instance))
    }

    fn select_image(images: &[Image]) -> Option<String> {
        // Select the image closest to width 300
        images
            .iter()
            .min_by_key(|img| (img.width as i32 - 300).abs())
            .map(|img| img.url.clone())
    }

    pub async fn get_playlist(&mut self, playlist_id: &str) -> anyhow::Result<Vec<Track>> {
        let client = Client::new();
        let mut url = format!("{}/playlists/{}/tracks", BASE, playlist_id);
        let mut tracks = Vec::new();

        loop {
            let resp = client
                .get(&url)
                .bearer_auth(self.0.get_access_token().await?)
                .send()
                .await?
                .json::<PlaylistTracks>()
                .await?;

            for item in resp.items {
                let t = &item.track;
                tracks.push(Track {
                    name: t.name.clone(),
                    id: t.id.clone(),
                    artists: t.artists.clone(),
                    album_name: t.album.name.clone(),
                    image_url: Self::select_image(&t.album.images),
                    duration_ms: t.duration_ms,
                    spotify_url: t.external_urls.spotify.clone(),
                    track_number: t.track_number,
                    explicit: t.explicit,
                });
            }

            if let Some(next_url) = resp.next {
                url = next_url;
            } else {
                break;
            }
        }

        Ok(tracks)
    }

    pub async fn get_track(&mut self, track_id: &str) -> anyhow::Result<Track> {
        let client = Client::new();
        let url = format!("{}/tracks/{}", BASE, track_id);

        let text = client
            .get(&url)
            .bearer_auth(self.0.get_access_token().await?)
            .send()
            .await?
            .text()
            .await?;

        println!("{}", text);

        todo!();

        let t = client
            .get(&url)
            .bearer_auth(self.0.get_access_token().await?)
            .send()
            .await?
            .json::<SpotifyTrack>()
            .await?;

        Ok(Track {
            name: t.name,
            id: t.id,
            artists: t.artists,
            album_name: t.album.name,
            image_url: Self::select_image(&t.album.images),
            duration_ms: t.duration_ms,
            spotify_url: t.external_urls.spotify,
            track_number: t.track_number,
            explicit: t.explicit,
        })
    }
}
