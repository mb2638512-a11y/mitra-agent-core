//! SRT and WebVTT subtitle serialization with strict timestamp validation.

use crate::pipeline::TranscriptSegment;

fn validate(segments: &[TranscriptSegment]) -> Result<(), String> {
    if segments.is_empty() || segments.len() > 5_000 {
        return Err("transcript must contain 1 to 5000 segments".into());
    }
    let mut previous_end = 0_u64;
    for segment in segments {
        if segment.start_ms >= segment.end_ms
            || segment.start_ms < previous_end
            || segment.text.trim().is_empty()
            || segment.text.chars().count() > 10_000
        {
            return Err("transcript contains invalid, overlapping or oversized segments".into());
        }
        previous_end = segment.end_ms;
    }
    Ok(())
}

fn timestamp(milliseconds: u64, separator: char) -> String {
    let hours = milliseconds / 3_600_000;
    let minutes = (milliseconds / 60_000) % 60;
    let seconds = (milliseconds / 1_000) % 60;
    let millis = milliseconds % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}{separator}{millis:03}")
}

fn safe_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

pub fn to_srt(segments: &[TranscriptSegment]) -> Result<String, String> {
    validate(segments)?;
    let mut output = String::new();
    for (index, segment) in segments.iter().enumerate() {
        output.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            index + 1,
            timestamp(segment.start_ms, ','),
            timestamp(segment.end_ms, ','),
            safe_text(&segment.text)
        ));
    }
    Ok(output)
}

pub fn to_vtt(segments: &[TranscriptSegment]) -> Result<String, String> {
    validate(segments)?;
    let mut output = String::from("WEBVTT\n\n");
    for segment in segments {
        output.push_str(&format!(
            "{} --> {}\n{}\n\n",
            timestamp(segment.start_ms, '.'),
            timestamp(segment.end_ms, '.'),
            safe_text(&segment.text)
        ));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<TranscriptSegment> {
        vec![
            TranscriptSegment {
                start_ms: 1_250,
                end_ms: 3_500,
                text: "Hello <world>".into(),
            },
            TranscriptSegment {
                start_ms: 4_000,
                end_ms: 5_250,
                text: "Next line".into(),
            },
        ]
    }

    #[test]
    fn renders_srt_with_numbered_cues_and_comma_milliseconds() {
        let output = to_srt(&sample()).unwrap();
        assert!(output.contains("1\n00:00:01,250 --> 00:00:03,500"));
        assert!(output.contains("Hello &lt;world&gt;"));
        assert!(output.contains("2\n00:00:04,000 --> 00:00:05,250"));
    }

    #[test]
    fn renders_webvtt_with_header_and_dot_milliseconds() {
        let output = to_vtt(&sample()).unwrap();
        assert!(output.starts_with("WEBVTT\n\n"));
        assert!(output.contains("00:00:01.250 --> 00:00:03.500"));
    }

    #[test]
    fn rejects_overlapping_or_reversed_cues() {
        let mut segments = sample();
        segments[1].start_ms = 3_000;
        assert!(to_srt(&segments).is_err());
        segments[1].start_ms = 5_000;
        segments[1].end_ms = 4_000;
        assert!(to_vtt(&segments).is_err());
    }
}
