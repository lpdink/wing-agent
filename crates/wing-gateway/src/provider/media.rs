use std::collections::HashMap;

use bytes::Bytes;
use serde_json::{Value, json};

use crate::boundary::{
    CancellationToken, Document, model::ModelContent, provider::ModelRequest, storage::MediaRef,
};

use super::transport::Transport;

pub(super) const FOLLOWUP_GUIDE: &str =
    "Images read by the preceding tool results are attached below.";
const UNAVAILABLE: &str = "(image unavailable: stored image bytes could not be read; re-read the file to attach it again)";

#[derive(Clone, Copy)]
pub(super) struct ImagePolicy {
    count: u64,
    count_quantum: u64,
    bytes: u64,
    byte_quantum: u64,
}

impl ImagePolicy {
    pub(super) fn from_config(effective: &Document) -> Self {
        let images = effective.get("images").unwrap_or(&Value::Null);
        Self {
            count: images["max_images"].as_u64().unwrap_or(0),
            count_quantum: images["count_quantum"].as_u64().unwrap_or(8).max(1),
            bytes: images["request_budget_bytes"].as_u64().unwrap_or(36 << 20),
            byte_quantum: images["evict_quantum_bytes"]
                .as_u64()
                .unwrap_or(18 << 20)
                .max(1),
        }
    }
}

#[derive(Clone, Copy)]
enum Omission {
    NoVision,
    TooLarge,
    Budget,
}

pub(super) enum MediaSlot {
    Image { mime: String, bytes: Bytes },
    Placeholder(String),
}

fn plan(
    sizes: &[i64],
    policy: ImagePolicy,
    vision: bool,
    cap: Option<u64>,
) -> Vec<Option<Omission>> {
    if !vision {
        return vec![Some(Omission::NoVision); sizes.len()];
    }
    let mut plans: Vec<_> = sizes
        .iter()
        .map(|&size| {
            cap.zip(u64::try_from(size).ok())
                .filter(|&(cap, size)| size > cap)
                .map(|_| Omission::TooLarge)
        })
        .collect();
    let eligible: Vec<_> = plans
        .iter()
        .enumerate()
        .filter_map(|(index, plan)| {
            plan.is_none()
                .then_some((index, encoded_size(sizes[index])))
        })
        .collect();
    let count_drops = if policy.count > 0 {
        round_up(
            (eligible.len() as u128).saturating_sub(policy.count.into()),
            policy.count_quantum.into(),
        )
    } else {
        0
    };
    let total: u128 = eligible.iter().map(|&(_, size)| size).sum();
    let target = round_up(
        total.saturating_sub(policy.bytes.into()),
        policy.byte_quantum.into(),
    );
    let mut freed = 0;
    for (position, (index, bytes)) in eligible.into_iter().enumerate() {
        if position as u128 >= count_drops && freed >= target {
            break;
        }
        plans[index] = Some(Omission::Budget);
        freed += bytes;
    }
    plans
}

fn round_up(value: u128, quantum: u128) -> u128 {
    value.div_ceil(quantum) * quantum
}

pub(super) fn attachments(content: &ModelContent) -> (&[MediaRef], bool) {
    match content {
        ModelContent::User { media, .. } => (media, true),
        ModelContent::Tool { media, .. } => (media, false),
        _ => (&[], false),
    }
}

pub(super) struct MediaPlan {
    omissions: Vec<Option<Omission>>,
}

impl MediaPlan {
    pub(super) fn new(request: &ModelRequest, transport: &Transport, policy: ImagePolicy) -> Self {
        let sizes: Vec<_> = request
            .snapshot
            .messages
            .iter()
            .chain(request.tail.iter())
            .flat_map(|message| {
                attachments(&message.content)
                    .0
                    .iter()
                    .map(|media| media.bytes)
            })
            .collect();
        let vision = transport
            .config
            .options
            .get("models")
            .and_then(Value::as_array)
            .map_or(request.model.vision, |models| {
                models
                    .iter()
                    .find(|model| model["name"].as_str() == Some(&request.model.model_name))
                    .is_some_and(|model| model["capabilities"]["vision"].as_bool() == Some(true))
            });
        let omissions = plan(&sizes, policy, vision, transport.image_max_bytes);
        Self { omissions }
    }
}

fn encoded_size(size: i64) -> u128 {
    (size.max(0) as u128).div_ceil(3) * 4
}

pub(super) async fn load(
    request: &ModelRequest,
    plan: MediaPlan,
    stop: &CancellationToken,
) -> Vec<Vec<MediaSlot>> {
    let messages = || request.snapshot.messages.iter().chain(request.tail.iter());
    let plans = plan.omissions;
    let mut accepted_lengths = HashMap::<&str, usize>::new();
    for (reference, plan) in messages()
        .flat_map(|message| attachments(&message.content).0)
        .zip(&plans)
    {
        if plan.is_none()
            && let Ok(bytes) = usize::try_from(reference.bytes)
            && bytes != 0
        {
            let length = accepted_lengths.entry(&reference.id).or_default();
            *length = (*length).max(bytes);
        }
    }
    let mut plans = plans.into_iter();
    let mut result =
        Vec::with_capacity(request.snapshot.messages.len() + usize::from(request.tail.is_some()));
    let mut cache = HashMap::<&str, Option<Bytes>>::new();
    for message in messages() {
        let (refs, user) = attachments(&message.content);
        let mut slots = Vec::with_capacity(refs.len());
        for (reference, omission) in refs.iter().zip(plans.by_ref().take(refs.len())) {
            let slot = match omission {
                Some(reason) => {
                    let path = if user
                        && matches!(reason, Omission::NoVision)
                        && let Some(reader) = &request.media
                    {
                        match reader.path(&reference.id, stop).await {
                            Ok(path) => path,
                            Err(error) => {
                                tracing::warn!(kind = ?error.kind, "could not resolve session image path");
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let text = match (reason, user, path) {
                        (Omission::NoVision, true, Some(path)) => format!("(image omitted: this model does not accept image input; the image is saved at {})", path.display()),
                        (Omission::NoVision, true, None) => "(image omitted: this model does not accept image input; the image is kept in the session)".into(),
                        (Omission::NoVision, false, _) => "(image omitted: this model does not accept image input)".into(),
                        (Omission::TooLarge, _, _) => "(image omitted: exceeds this provider's per-image size limit)".into(),
                        (Omission::Budget, true, _) => "(image omitted from this request: context image budget; the image is still in the session)".into(),
                        (Omission::Budget, false, _) => "(image omitted from this request: context image budget; re-read the file to attach it again)".into(),
                    };
                    MediaSlot::Placeholder(text)
                }
                None => {
                    let bytes = if let Some(&max) = accepted_lengths.get(reference.id.as_str()) {
                        if !cache.contains_key(reference.id.as_str()) {
                            let bytes = match &request.media {
                                Some(reader) => match reader.read(&reference.id, stop).await {
                                    Ok(bytes) => bytes
                                        .filter(|bytes| !bytes.is_empty() && bytes.len() <= max),
                                    Err(error) => {
                                        tracing::warn!(kind = ?error.kind, "could not read session image");
                                        None
                                    }
                                },
                                None => None,
                            };
                            cache.insert(&reference.id, bytes);
                        }
                        cache[reference.id.as_str()]
                            .as_ref()
                            .filter(|bytes| Ok(bytes.len()) == usize::try_from(reference.bytes))
                    } else {
                        None
                    };
                    match bytes {
                        Some(bytes) => MediaSlot::Image {
                            mime: reference.mime.clone(),
                            bytes: bytes.clone(),
                        },
                        None => {
                            tracing::warn!("session image degraded to a placeholder");
                            MediaSlot::Placeholder(UNAVAILABLE.into())
                        }
                    }
                }
            };
            slots.push(slot);
        }
        result.push(slots);
    }
    result
}

pub(super) fn image_block(anthropic: bool, mime: &str, encoded: &str) -> Value {
    if anthropic {
        json!({"type":"image", "source":{"type":"base64", "media_type":mime, "data":encoded}})
    } else {
        json!({"type":"image_url", "image_url":{"url":format!("data:{mime};base64,{encoded}")}})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_sizes_and_wide_caps_keep_the_exact_image_and_budget_comparisons() {
        let policy = ImagePolicy {
            count: 0,
            count_quantum: 8,
            bytes: u64::MAX,
            byte_quantum: 1,
        };
        assert!(matches!(
            plan(&[i64::MAX, -1], policy, true, Some(i64::MAX as u64 - 1)).as_slice(),
            [Some(Omission::TooLarge), None]
        ));
        for cap in [i64::MAX as u64, 1 << 63, u64::MAX] {
            assert!(matches!(
                plan(&[i64::MAX, -1], policy, true, Some(cap)).as_slice(),
                [None, None]
            ));
        }
        assert!(matches!(
            plan(&[i64::MAX, i64::MAX], policy, true, Some(u64::MAX)).as_slice(),
            [Some(Omission::Budget), None]
        ));
    }
}
