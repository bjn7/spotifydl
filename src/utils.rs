use crate::api2::Track;
use directories::UserDirs;
use std::path::PathBuf;

pub fn build_search_query(metadata: &Track) -> String {
    let collaborator_artist = if metadata.artists.len() > 2 {
        let joined = metadata
            .artists
            .iter()
            .skip(1)
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        format!("ft {}", joined)
    } else {
        String::new()
    };
    format!(
        "ytsearch1:{} {} {}",
        metadata.artists[0].name, metadata.name, collaborator_artist
    )
}

// Switched to OAuth2. The embed lacks necessary data, and there are also todo for a song search feature, which the embed can't support.

// pub async fn extract_json(url: &str) -> anyhow::Result<String> {
//     let res = reqwest::get(format!("https://open.spotify.com/embed/{url}")).await?;
//     let mut html = res.text().await.unwrap();
//     let required_start_pos = html
//         .find("<script id=\"__NEXT_DATA__\" type=\"application/json\">")
//         .ok_or_else(|| anyhow::Error::msg("failed to find start pos of the required json"))?
//         + 51;
//     let required_end_pos = html
//         .rfind("</script>")
//         .ok_or_else(|| anyhow::Error::msg("failed to find start pos of the required json"))?;
//     Ok(html.drain(required_start_pos..required_end_pos).collect())
// }

pub fn get_base_dir() -> PathBuf {
    let user_dirs = UserDirs::new().expect("Could not determine user directories");
    
    match user_dirs.audio_dir() {
        Some(dir) => dir.to_path_buf(),
        None => {
            // Fallback to creating a ~/Music directory if none is configured
            let fallback = user_dirs.home_dir().join("Music");
            std::fs::create_dir_all(&fallback).expect("Failed to create fallback Music directory");
            fallback
        }
    }
}

const BASE62_CHARSET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
pub fn base62_to_hex(base62: &str) -> anyhow::Result<String> {
    let mut num: u128 = 0;

    for c in base62.bytes() {
        let val = BASE62_CHARSET
            .iter()
            .position(|&x| x == c)
            .ok_or_else(|| anyhow::anyhow!("Invalid Base62 character: {}", c as char))?;
        num = num
            .checked_mul(62)
            .and_then(|n| n.checked_add(val as u128))
            .ok_or_else(|| anyhow::anyhow!("Number too large"))?;
    }

    Ok(format!("{:032x}", num))
}

pub fn hex_to_base62(hex: &str) -> Result<String, String> {
    let mut num = u128::from_str_radix(hex, 16).unwrap();
    let mut result = Vec::new();

    while num > 0 {
        let rem = (num % 62) as usize;
        result.push(BASE62_CHARSET[rem] as char);
        num /= 62;
    }

    if result.is_empty() {
        result.push('0');
    }

    result.reverse();
    Ok(result.into_iter().collect())
}