//! The text stage — every line of text a recognition model reads in an
//! image, one `pan:TextLine` record per line, all hung off one `pan:textData`
//! reference on the image (declared in pan.ttl).
//!
//! The node (Apple Vision text recognition, through Iris) answers
//! `POST /percept/ocr` with one JSON object: `lines` (`[]` when there is no
//! text), each with `text`, `confidence` and `box` (`x`, `y`, `width`,
//! `height` as fractions of the image, measured from its top-left corner);
//! `image_width` / `image_height` of the image it read; and `model`,
//! `revision`, `os_version` and `provider`. Apple changes these models with
//! the operating system, so the revision and the OS build are kept with
//! every run.
//!
//! Every line is kept, whatever its confidence. A render that only imitates
//! writing comes back as nonsense lines, and the confidence is the one way
//! to tell; filtering is the reader's call.
//!
//! On disk, beside the record file the stage engine writes:
//!   image/enrichment/text/YYYY/MM/DD/<source file name>.text.<model>.json   the node's whole answer
//!   image/enrichment/text/YYYY/MM/DD/<source file name>.text.<model>.nq     the reference + TextLine records

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;

use crate::enrich::EnrichmentRecord;
use crate::{gen_pan_id, write_atomic, Pan};

/// Config key and data-file directory of the stage.
pub const STAGE: &str = "text";
/// The reference predicate on the image.
pub const REF_LOCAL: &str = "textData";
/// The record class.
pub const CLASS: &str = "TextLine";

/// The node's answer, as it came.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct TextAnswer {
    /// Absent is the node failing; `[]` is an image with no text.
    pub lines: Option<Vec<TextLine>>,
    pub image_width: Option<f64>,
    pub image_height: Option<f64>,
    #[serde(default)]
    pub revision: Option<serde_json::Value>,
    #[serde(default)]
    pub os_version: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
}

/// One line as the node reported it.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct TextLine {
    #[serde(default)]
    pub text: String,
    pub confidence: Option<f64>,
    #[serde(rename = "box")]
    pub bbox: Option<FractionBox>,
}

/// A box as fractions of the image's width and height, from the top-left.
#[derive(Debug, Clone, Copy, Deserialize, Default)]
pub struct FractionBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl FractionBox {
    /// `x1,y1,x2,y2` in pixels, the way every other `pan:bbox` is written.
    fn pixels(&self, w: f64, h: f64) -> String {
        let r = |v: f64| format!("{}", (v * 10.0).round() / 10.0);
        format!(
            "{},{},{},{}",
            r(self.x * w),
            r(self.y * h),
            r((self.x + self.width) * w),
            r((self.y + self.height) * h)
        )
    }
}

impl TextAnswer {
    /// The revision as text: Apple reports a number, a server may send a string.
    pub fn revision_text(&self) -> Option<String> {
        match &self.revision {
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            Some(serde_json::Value::Number(n)) => Some(n.to_string()),
            _ => None,
        }
    }
}

/// The records for one answer, in the order the node gave the lines.
fn records(answer: &TextAnswer, model: &str) -> Result<Vec<EnrichmentRecord>> {
    let Some(lines) = &answer.lines else {
        return Err(anyhow!("text answer carries no lines list"));
    };
    let (w, h) = match (answer.image_width, answer.image_height) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => (w, h),
        _ if lines.is_empty() => (0.0, 0.0),
        _ => return Err(anyhow!("text answer has lines but no image size to place them")),
    };
    let mut out = Vec::with_capacity(lines.len());
    for (n, l) in lines.iter().enumerate() {
        let b = l.bbox.ok_or_else(|| anyhow!("text line {n}: no box"))?;
        let c = l.confidence.ok_or_else(|| anyhow!("text line {n}: no confidence"))?;
        out.push(
            EnrichmentRecord::new(gen_pan_id(), CLASS, model)
                .field("text", &l.text)
                .field("score", format!("{:.4}", c))
                .field("bbox", b.pixels(w, h)),
        );
    }
    Ok(out)
}

impl Pan {
    /// Record one text run for an image: the node's whole answer beside the
    /// record, one TextLine per line hung off a fresh reference that names
    /// the model's revision and the OS build that ran it. A run that read no
    /// text writes the reference with no records, so the image is done for
    /// this model. An answer with no `lines` list is refused here so the
    /// image stays pending.
    pub fn write_text(&self, id: &str, model: &str, answer: &TextAnswer, raw: &serde_json::Value) -> Result<String> {
        let recs = records(answer, model)?;
        let answer_rel = self.enrichment_file(id, STAGE, model, "json")?;
        let side = self.layout.abs(&answer_rel);
        if let Some(p) = side.parent() {
            std::fs::create_dir_all(p).context("create text dir")?;
        }
        write_atomic(&side, serde_json::to_string_pretty(raw)?.as_bytes())
            .with_context(|| format!("write {}", side.display()))?;
        let revision = answer.revision_text();
        self.write_enrichment(
            id,
            STAGE,
            REF_LOCAL,
            model,
            &recs,
            crate::RecordFile::default()
                .with_model_reply(&answer_rel)
                .with_provenance(revision.as_deref(), answer.provider.as_deref(), answer.os_version.as_deref()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(v: serde_json::Value) -> TextAnswer {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn lines_become_records_with_pixel_boxes_and_every_confidence_kept() {
        let a = answer(serde_json::json!({
            "lines": [
                {"text": "Sample", "confidence": 1, "box": {"x": 0.1, "y": 0.25, "width": 0.5, "height": 0.1}},
                {"text": "xq#", "confidence": 0.3, "box": {"x": 0, "y": 0, "width": 0.01, "height": 0.01}}
            ],
            "image_width": 1000, "image_height": 800, "revision": 3,
            "os_version": "Version 27.0.1", "provider": "mac", "model": "apple-vision-text"
        }));
        let r = records(&a, "apple-vision-text").unwrap();
        assert_eq!(r.len(), 2, "a low-confidence line is kept");
        let fields = |i: usize| r[i].fields.iter().cloned().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(fields(0)["bbox"], "100,200,600,280");
        assert_eq!(fields(0)["text"], "Sample");
        assert_eq!(fields(1)["score"], "0.3000");
        assert_eq!(a.revision_text().as_deref(), Some("3"));
    }

    #[test]
    fn no_text_is_a_finding_and_no_list_is_a_failure() {
        let none = answer(serde_json::json!({"lines": [], "revision": 3}));
        assert!(records(&none, "m").unwrap().is_empty());
        assert!(records(&answer(serde_json::json!({})), "m").is_err());
        let unplaced = answer(serde_json::json!({"lines": [{"text": "a", "confidence": 1, "box": {"x": 0, "y": 0, "width": 1, "height": 1}}]}));
        assert!(records(&unplaced, "m").is_err(), "a line with no image size cannot be placed");
    }
}
