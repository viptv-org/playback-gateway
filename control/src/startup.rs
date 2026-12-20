use playback_engine::MediaOptionCheck;
use std::{path::PathBuf, time::Duration};

pub const MEDIA_OPTION_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn check_media_options(ffmpeg: &PathBuf, ffprobe: &PathBuf, limit: Duration) -> bool {
    match playback_engine::verify_media_options(ffmpeg, ffprobe, limit).await {
        MediaOptionCheck::Accepted => true,
        MediaOptionCheck::Rejected(failure) => {
            tracing::error!("{}", failure.message());
            false
        }
        MediaOptionCheck::Inconclusive(warning) => {
            tracing::warn!("{}", warning.message());
            true
        }
    }
}
