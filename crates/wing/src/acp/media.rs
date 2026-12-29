//! Session-scoped tool previews. Never open a local path supplied by a tool.

use std::time::Duration;

use agent_client_protocol::schema::v1::{
    ContentBlock, ImageContent, SessionUpdate, ToolCallContent,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use wing_api_client::{GatewayClient, MAX_MEDIA_BODY_BYTES};

use crate::protocol::{MediaRef, is_media_id, media_id_of};
use crate::util::format::image_label;

pub(super) fn label(index: usize, image: &MediaRef) -> String {
    if image.bytes.checked_add(512).is_some() {
        image_label(index + 1, image.width, image.height, image.bytes)
    } else {
        format!("[Image #{} {}×{}]", index + 1, image.width, image.height)
    }
}

/// Bound the cumulative preview bytes and wait across a history replay or single tool result.
pub(super) struct Previews<'a> {
    http: &'a GatewayClient,
    sid: &'a str,
    remaining: usize,
    deadline: tokio::time::Instant,
}

impl<'a> Previews<'a> {
    pub fn new(http: &'a GatewayClient, sid: &'a str) -> Self {
        Self {
            http,
            sid,
            remaining: MAX_MEDIA_BODY_BYTES,
            deadline: tokio::time::Instant::now() + Duration::from_secs(3),
        }
    }

    async fn image(&mut self, image: &MediaRef) -> Option<ContentBlock> {
        let size = usize::try_from(image.bytes).ok()?;
        if size == 0 || !is_media_id(&image.id) || tokio::time::Instant::now() >= self.deadline {
            return None;
        }
        self.remaining = self.remaining.checked_sub(size)?;
        let bytes =
            tokio::time::timeout_at(self.deadline, self.http.read_media(self.sid, &image.id))
                .await
                .ok()?
                .ok()?;
        if bytes.len() != size
            || media_id_of(&bytes) != image.id
            || image::guess_format(&bytes).ok()?.to_mime_type() != image.mime
        {
            return None;
        }
        Some(ContentBlock::Image(ImageContent::new(
            STANDARD.encode(&bytes),
            image.mime.clone(),
        )))
    }

    pub async fn append(&mut self, update: &mut SessionUpdate, media: &[MediaRef]) {
        let SessionUpdate::ToolCallUpdate(update) = update else {
            return;
        };
        let content = update.fields.content.get_or_insert_with(Vec::new);
        for (index, image) in media.iter().enumerate() {
            let block = self.image(image).await.unwrap_or_else(|| {
                ContentBlock::from(format!("{} preview unavailable", label(index, image)))
            });
            content.push(ToolCallContent::from(block));
        }
    }
}
