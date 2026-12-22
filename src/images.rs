//! pi's image limits apply to base64 sent on the wire, including images returned by tools.
//! A narrower model may be selected after an image was recorded in the transcript.
use std::borrow::Cow;
use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder as _, ImageReader};
use serde_json::Value;

use super::config::{Api, Model};
use super::message::{Block, Fault, Message, Outcome};

const DEFAULT_BYTES: u64 = 4_718_592;
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;

fn positive(options: &Value, key: &str, default: u64) -> u64 {
    options[key].as_u64().filter(|n| *n > 0).unwrap_or(default)
}

/// Return the original bytes unchanged when they already fit (including animated images).
fn resize(data: &[u8], options: &Value) -> Result<Option<Vec<u8>>, String> {
    let width = positive(options, "maxWidth", 2000).min(u32::MAX as u64) as u32;
    let height = positive(options, "maxHeight", 2000).min(u32::MAX as u64) as u32;
    let budget = positive(options, "maxBytes", DEFAULT_BYTES);
    let quality = positive(options, "jpegQuality", 80).min(100) as u8;
    let fits = |size: usize| size.div_ceil(3) as u64 * 4 <= budget;
    let mut reader =
        ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let (w, h) = decoder.dimensions();
    if w <= width && h <= height && fits(data.len()) {
        return Ok(None);
    }
    if decoder.total_bytes() > MAX_DECODED_BYTES {
        return Err("image is too large to decode".into());
    }
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut picture = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    picture.apply_orientation(orientation);
    if picture.width() > width || picture.height() > height {
        picture = picture.resize(width, height, FilterType::Triangle);
    }
    if picture.color().has_alpha() {
        let mut background = image::RgbImage::from_pixel(
            picture.width(),
            picture.height(),
            image::Rgb([255, 255, 255]),
        );
        for (dst, src) in background.pixels_mut().zip(picture.to_rgba8().pixels()) {
            for (d, c) in dst.0.iter_mut().zip(src.0) {
                *d = (255 - (255 - c as u16) * src[3] as u16 / 255) as u8;
            }
        }
        picture = DynamicImage::ImageRgb8(background);
    } else {
        picture = DynamicImage::ImageRgb8(picture.into_rgb8());
    }
    loop {
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality)
            .encode_image(&picture)
            .map_err(|e| e.to_string())?;
        if fits(out.len()) {
            return Ok(Some(out));
        }
        if picture.width() == 1 && picture.height() == 1 {
            return Err(format!("cannot fit the image into the model's {budget} byte limit"));
        }
        picture = picture.resize(
            (picture.width() * 3 / 4).max(1),
            (picture.height() * 3 / 4).max(1),
            FilterType::Triangle,
        );
    }
}

pub(super) fn from_file(data: &[u8], mime: &str) -> Result<Block, String> {
    match resize(data, &Value::Null)? {
        Some(jpeg) => Ok(Block::Image { mime: "image/jpeg".into(), data: STANDARD.encode(jpeg) }),
        None => Ok(Block::Image { mime: mime.into(), data: STANDARD.encode(data) }),
    }
}

fn without_images(blocks: &[Block], note: &str) -> Vec<Block> {
    let mut previous_image = false;
    let mut result = Vec::new();
    for block in blocks {
        if matches!(block, Block::Image { .. }) {
            if !previous_image {
                result.push(Block::text(note));
            }
            previous_image = true;
        } else {
            result.push(block.clone());
            previous_image = false;
        }
    }
    result
}

/// Claude rejects images inside a failed tool result. Keep the result text in
/// place and send the accompanying images after every result of this turn.
pub(super) fn result_blocks<'a>(
    blocks: &'a [Block],
    id: &str,
    name: &str,
    split: bool,
    after: &mut Vec<Block>,
) -> Cow<'a, [Block]> {
    if !split || !blocks.iter().any(|b| matches!(b, Block::Image { .. })) {
        return Cow::Borrowed(blocks);
    }
    after.push(Block::text(format!("Images from the error result of tool call {id} ({name}):")));
    after.extend(blocks.iter().filter(|b| matches!(b, Block::Image { .. })).cloned());
    Cow::Owned(without_images(blocks, "(image attached after the tool results)"))
}

pub(super) fn prepare<'a>(model: &Model, messages: &'a [Message]) -> Outcome<Cow<'a, [Message]>> {
    let mut prepared = Cow::Borrowed(messages);
    // pi-messages forwards the transcript to the gateway, which performs any
    // model-specific downgrade itself. Still apply the gateway's input limits.
    if !model.images && model.api != Api::PiMessages {
        for (i, message) in messages.iter().enumerate() {
            if message.content().iter().any(|b| matches!(b, Block::Image { .. })) {
                match &mut prepared.to_mut()[i] {
                    Message::User { content } => {
                        *content = without_images(
                            content,
                            "(image omitted: model does not support images)",
                        );
                    },
                    Message::ToolResult { content, .. } => {
                        *content = without_images(
                            content,
                            "(tool image omitted: model does not support images)",
                        );
                    },
                    Message::Assistant(_) => (),
                }
            }
        }
        return Ok(prepared);
    }
    let limits = &model.input_limits["images"];
    let max_message = positive(limits, "maxPerMessage", u64::MAX);
    let max_request = positive(limits, "maxPerRequest", u64::MAX);
    let mut total = 0;
    for (i, message) in messages.iter().enumerate() {
        let mut count = 0;
        for (j, block) in message.content().iter().enumerate() {
            let Block::Image { data, .. } = block else { continue };
            count += 1;
            total += 1;
            if count > max_message {
                return Err(Fault::failed(format!(
                    "{} accepts at most {max_message} images per message",
                    model.name()
                )));
            }
            if total > max_request {
                return Err(Fault::Overflow(format!(
                    "{} accepts at most {max_request} images per request",
                    model.name()
                )));
            }
            let bytes = STANDARD.decode(data).map_err(|_| Fault::failed("invalid base64 image"))?;
            if let Some(jpeg) = resize(&bytes, &limits["resize"]).map_err(Fault::failed)? {
                let blocks = match &mut prepared.to_mut()[i] {
                    Message::User { content } | Message::ToolResult { content, .. } => content,
                    Message::Assistant(reply) => &mut reply.content,
                };
                blocks[j] = Block::Image { mime: "image/jpeg".into(), data: STANDARD.encode(jpeg) };
            }
        }
    }
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn fits_tool_images_after_switching_without_rewriting_the_session() {
        let mut png = Cursor::new(vec![]);
        DynamicImage::new_rgba8(64, 32).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let original = from_file(png.get_ref(), "image/png").unwrap();
        let mut messages = vec![Message::ToolResult {
            id: "c1".into(),
            name: "read".into(),
            content: vec![original.clone()],
            error: false,
            details: Value::Null,
        }];
        let model = Model {
            images: true,
            input_limits: json!({"images":{"resize":{"maxWidth":16,"maxHeight":12,"maxBytes":1000},"maxPerRequest":1}}),
            ..Model::default()
        };
        let prepared = prepare(&model, &messages).unwrap();
        let Block::Image { data, mime } = &prepared[0].content()[0] else { panic!() };
        assert_eq!(mime, "image/jpeg");
        assert!(data.len() <= 1000);
        let fit = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
        assert_eq!((fit.width(), fit.height()), (16, 8));
        assert_eq!(messages[0].content()[0], original);
        messages.push(Message::User { content: vec![original] });
        assert!(matches!(prepare(&model, &messages), Err(Fault::Overflow(_))));
        let plain = prepare(&Model::default(), &messages).unwrap();
        assert_eq!(
            plain[0].content(),
            [Block::text("(tool image omitted: model does not support images)")]
        );
        assert_eq!(
            plain[1].content(),
            [Block::text("(image omitted: model does not support images)")]
        );
        assert!(matches!(messages[1].content()[0], Block::Image { .. }));
    }
}
