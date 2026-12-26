//! XMP authoring + reading for PNG media.
//!
//! The two-tier packet model:
//!   - Pan ALWAYS authors its own `pan:` block (identity: `pan:id`, `pan:mediaPath`,
//!     `pan:createdDate`) on the root `<rdf:Description>`.
//!   - App namespaces (copia:, dc:, …) are written beside it as OPAQUE
//!     PASSTHROUGH — Pan judges nothing about their meaning.
//!   - Optional sub-subject Descriptions (`rdf:about="…"`) carry app-scoped
//!     facts about parts of the media (regions etc.) — generic RDF, no
//!     app-specific shaping here.
//!
//! XMP is read back with oxigraph's real RDF/XML parser ([`parse_packet`]),
//! never with regexes over RDF/XML, which are brittle the instant any other
//! writer appears.
//!
//! NON-NEGOTIABLE INVARIANT (held by a test): stamping metadata into a
//! PNG preserves the PIXELS exactly, so [`image_sha256`] before == after.
//! (`image_sha256` hashes every block of the PNG but the XMP —
//! it is NOT an identity; identity is the assigned panId.)

use anyhow::{anyhow, Context, Result};
use oxigraph::io::RdfFormat;
use oxigraph::model::Term;
use oxigraph::store::Store;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

use crate::config::PAN_NS;

const RDF_NS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

// ── Packet authoring ───────────────────────────────────────────────────────

/// A field value: scalar or unordered multi-value (serialized as `rdf:Bag`).
#[derive(Debug, Clone)]
pub enum FieldValue {
    Scalar(String),
    Bag(Vec<String>),
}

/// Escape text for XML character data / attribute values.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// One field inside a Description: a scalar, or an rdf:Bag of members.
fn serialize_field(prefix: &str, local: &str, value: &FieldValue, indent: &str) -> String {
    match value {
        FieldValue::Scalar(s) => {
            format!(
                "{indent}<{prefix}:{local}>{}</{prefix}:{local}>\n",
                xml_escape(s)
            )
        }
        FieldValue::Bag(members) => {
            let mut out = format!("{indent}<{prefix}:{local}><rdf:Bag>");
            for m in members {
                out.push_str(&format!("<rdf:li>{}</rdf:li>", xml_escape(m)));
            }
            out.push_str(&format!("</rdf:Bag></{prefix}:{local}>\n"));
            out
        }
    }
}

/// The thumbnail reference as written in the image's XMP `pan:thumbnail`
/// struct: the Thumbnail node's id (every reference in the file carries its
/// own pan:id), its path relative to the media root,
/// its pixel size, and when Pan made it — the same pan:producedDate the
/// Thumbnail node carries in the graph (pan issue #27).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThumbRef {
    pub id: String,
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub produced_date: String,
}

#[derive(Debug, Clone, Default)]
pub struct ImagePacket {
    /// The media object's full IRI (`pan:id`).
    pub iri: String,
    /// `pan:createdDate`. Written on its own because the ontology requires
    /// exactly one and the file is unreadable as a Pan image without it.
    pub created_date: String,
    /// Every other flat property of the media object, in the order it is
    /// written: `(local name, value)`. Built from the field rosters in
    /// `Pan::image_packet_from`, never from a list kept here — a property
    /// added to a roster reaches the file with no edit in this file
    /// (pan issue #50: a list enumerated on this side lets properties fall
    /// short of the XMP).
    pub fields: Vec<(String, FieldValue)>,
    /// The thumbnail Pan made, with the Thumbnail node's own id.
    pub thumbnail: Option<ThumbRef>,
    /// `(reference predicate local name, references)`, e.g.
    /// `("regionData", [...])`. Empty groups are omitted.
    pub enrichment: Vec<(String, Vec<crate::enrich::EnrichmentRef>)>,
}

/// Serialize one enrichment reference bag as a flat property of the media object.
fn serialize_enrichment(
    local: &str,
    refs: &[crate::enrich::EnrichmentRef],
    indent: &str,
) -> String {
    let mut out = format!("{indent}<pan:{local}>\n{indent} <rdf:Bag>\n");
    for r in refs {
        out.push_str(&format!("{indent}  <rdf:li rdf:parseType=\"Resource\">\n"));
        out.push_str(&format!(
            "{indent}   <pan:id>&lt;pan/Enrichment/{}&gt;</pan:id>\n",
            xml_escape(&r.id)
        ));
        if !r.model.is_empty() {
            out.push_str(&format!(
                "{indent}   <pan:enrichmentModel>{}</pan:enrichmentModel>\n",
                xml_escape(&r.model)
            ));
        }
        out.push_str(&format!(
            "{indent}   <pan:path>{}</pan:path>\n",
            xml_escape(&r.path)
        ));
        if let Some(count) = r.count {
            out.push_str(&format!("{indent}   <pan:count>{count}</pan:count>\n"));
        }
        if let Some(reply) = &r.model_reply_path {
            out.push_str(&format!(
                "{indent}   <pan:modelReplyPath>{}</pan:modelReplyPath>\n",
                xml_escape(reply)
            ));
        }
        out.push_str(&format!(
            "{indent}   <pan:producedDate>{}</pan:producedDate>\n",
            xml_escape(&r.produced_date)
        ));
        out.push_str(&format!("{indent}  </rdf:li>\n"));
    }
    out.push_str(&format!("{indent} </rdf:Bag>\n{indent}</pan:{local}>\n"));
    out
}

/// Author a COMPLETE XMP packet from scratch — Pan is the authority for its
/// own media's metadata. Self-contained `<?xpacket?>`-wrapped, and readable
/// back through [`parse_packet`].
pub fn build_packet(p: &ImagePacket, addr: &crate::Addresses) -> String {
    compose_packet(None, &build_pan_description(p, addr))
}

/// Pan's own root Description: identity, size, caption, thumbnail and
/// enrichment references as FLAT properties of the media object — the same
/// shape the graph has and the same shape a producer's copia block uses, so a
/// viewer labels them "Media Path", not "Image Media Path" (no wrapper
/// struct). `rdf:about=""` is the standard Adobe form — it
/// resolves to the parser's base IRI, i.e. the media object. Nothing but pan:
/// vocabulary lives here — the file carries only the pan and copia
/// namespaces, never git-lex. Other namespaces ride in
/// their own Descriptions, untouched.
///
/// Identity and creation time are `pan:id` and `pan:createdDate`, in the
/// file AND in the graph — one spelling, no translation at the boundary.
/// pan:id is the universal id by owl:equivalentProperty
/// in pan.ttl, so a git-lex or subtexture query still finds it.
///
/// Every identity in the file is written in git-lex's angle-bracket form,
/// `<pan/Image/id>` — the same text a soul writes in frontmatter — never the
/// expanded IRI. The form is relative to the store's
/// root (`addr`), so the text is the same whatever root the store has.
pub fn build_pan_description(p: &ImagePacket, addr: &crate::Addresses) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("    <rdf:Description rdf:about=\"\"");
    out.push_str(&format!(" xmlns:pan=\"{PAN_NS}\">\n"));
    out.push_str(&format!(
        "      <pan:id>{}</pan:id>\n",
        xml_escape(&addr.bracket(&p.iri))
    ));
    out.push_str(&format!(
        "      <pan:createdDate>{}</pan:createdDate>\n",
        xml_escape(&p.created_date)
    ));
    // Every other flat property, in the order the packet carries them. One
    // element per value, never a Bag except where the caller asked for one:
    // a reader turns a bracket literal on pan:relatedToId into the edge, and
    // a Bag member would not sit on the predicate.
    for (local, value) in &p.fields {
        out.push_str(&serialize_field("pan", local, value, "      "));
    }
    if let Some(t) = &p.thumbnail {
        out.push_str("      <pan:thumbnail rdf:parseType=\"Resource\">\n");
        out.push_str(&format!(
            "       <pan:id>&lt;pan/Thumbnail/{}&gt;</pan:id>\n",
            xml_escape(&t.id)
        ));
        out.push_str(&format!(
            "       <pan:path>{}</pan:path>\n",
            xml_escape(&t.path)
        ));
        out.push_str(&format!("       <pan:width>{}</pan:width>\n", t.width));
        out.push_str(&format!("       <pan:height>{}</pan:height>\n", t.height));
        out.push_str(&format!(
            "       <pan:producedDate>{}</pan:producedDate>\n",
            xml_escape(&t.produced_date)
        ));
        out.push_str("      </pan:thumbnail>\n");
    }
    for (local, refs) in &p.enrichment {
        if refs.is_empty() {
            continue;
        }
        out.push_str(&serialize_enrichment(local, refs, "      "));
    }
    out.push_str("    </rdf:Description>\n");
    out
}

// ── PNG stamp (pixel-preserving) ────────────────────────────────────────────

/// Stamp an XMP packet into PNG bytes IN MEMORY, returning the new PNG bytes.
/// The pixel chunks are carried over untouched, any existing XMP chunk is
/// dropped, and the new packet is written as a UTF-8 iTXt chunk. Other text
/// chunks are kept.
///
/// The stamp invariant: the pixels are never decoded or re-encoded,
/// so `image_sha256(output) == image_sha256(input)` — a metadata edit
/// never touches the image. (The FILE bytes DO change.)
pub fn write_packet_into_png_bytes(png_bytes: &[u8], packet: &str) -> Result<Vec<u8>> {
    // Chunk surgery, not re-encoding: every chunk the producer wrote (IDAT,
    // sdapi `parameters`, EXIF, ICC, …) is copied byte-for-byte; only the XMP
    // chunk changes. Nothing is ever stripped.
    crate::pngchunk::replace_xmp(png_bytes, packet)
}

/// Read the XMP packet string out of PNG bytes (`XML:com.adobe.xmp` chunk,
/// any of the three text-chunk forms). Ok(None) if no XMP chunk is present.
pub fn read_xmp_packet_from_bytes(png_bytes: &[u8]) -> Result<Option<String>> {
    crate::pngchunk::read_xmp(png_bytes)
}

/// The root every address in a packet was written under before the platform
/// moved to `https://subtexture.org/`. Files written then still carry it.
const LEGACY_ROOT: &str = "https://repolex.ai/";
/// The root addresses are written under now.
const CURRENT_ROOT: &str = "https://subtexture.org/";

/// A packet with every address under the earlier root moved to the current
/// one, so a file written before the move reads exactly as one written after
/// it. Only an address is moved: the earlier root is replaced where it opens
/// an attribute value (a namespace declaration, `rdf:about`, `rdf:resource`)
/// or a bracketed address (`&lt;…&gt;`). The same characters inside an
/// element's text are left as written. Every reader goes
/// through this, so a file is read the same whichever root it was written
/// under, and the next write stores the current one.
pub fn canonical_addresses(packet: &str) -> std::borrow::Cow<'_, str> {
    if !packet.contains(LEGACY_ROOT) {
        return std::borrow::Cow::Borrowed(packet);
    }
    let mut out = String::with_capacity(packet.len());
    let mut rest = packet;
    while let Some(at) = rest.find(LEGACY_ROOT) {
        let before = &rest[..at];
        let opens_address = before.ends_with('"')
            || before.ends_with('\'')
            || before.ends_with("&lt;");
        out.push_str(before);
        out.push_str(if opens_address { CURRENT_ROOT } else { LEGACY_ROOT });
        rest = &rest[at + LEGACY_ROOT.len()..];
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// Split an XMP packet into its top-level `<rdf:Description …>…</rdf:Description>`
/// elements, verbatim. `pan_authored` says whether an element is Pan's own
/// root block (it declares the pan namespace and carries `pan:mediaPath`), which
/// Pan re-authors on every write; every OTHER Description is someone else's
/// and is preserved exactly as found.
pub fn split_descriptions(packet: &str) -> Vec<(bool, String)> {
    let packet = &canonical_addresses(packet);
    let Some(start) = find_rdf_open(packet) else {
        return Vec::new();
    };
    let Some(end) = packet.rfind("</rdf:RDF>") else {
        return Vec::new();
    };
    let body = &packet[start..end];
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = body[i..].find("<rdf:Description") {
        let s0 = i + off;
        // Find the matching close, allowing nested Descriptions (rare, but
        // parseType="Resource" structs never use the element name so a plain
        // depth count on the tag name is enough).
        let mut depth = 0usize;
        let mut j = s0;
        let mut close = None;
        while j < body.len() {
            if body[j..].starts_with("<rdf:Description") {
                // self-closing?
                let gt = body[j..].find('>').map(|g| j + g);
                match gt {
                    Some(g) if body[..g].ends_with('/') => {
                        if depth == 0 {
                            close = Some(g + 1);
                            break;
                        }
                        j = g + 1;
                        continue;
                    }
                    Some(g) => {
                        depth += 1;
                        j = g + 1;
                        continue;
                    }
                    None => break,
                }
            }
            if body[j..].starts_with("</rdf:Description>") {
                depth -= 1;
                j += "</rdf:Description>".len();
                if depth == 0 {
                    close = Some(j);
                    break;
                }
                continue;
            }
            j += body[j..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        }
        let Some(c) = close else { break };
        let elem = &body[s0..c];
        // Pan's own block is the one that names a pan media object as its
        // identity (`<pan:id>&lt;pan/Image/…&gt;`, or Video, or Media).
        // Files from an earlier Pan name it `<git-lex:id>` instead; that
        // block is Pan's too and is replaced,
        // not kept as a producer's. A producer's block never names a pan
        // media object, whatever pan: fields it tries to write.
        let pan_authored = elem.contains(PAN_NS)
            && ["Image", "Video", "Media"].iter().any(|class| {
                elem.contains(&format!("<pan:id>&lt;pan/{class}/"))
                    || elem.contains(&format!("<git-lex:id>&lt;pan/{class}/"))
            });
        out.push((pan_authored, elem.to_string()));
        i = c;
    }
    out
}

/// Assemble the packet Pan writes into the image: every Description that was
/// already there and is not Pan's own (kept verbatim — the producer's copia
/// block, an Adobe block, anything), then Pan's root Description. Standard
/// XMP wrapping. Pan never adds a third party's metadata; whatever is in the
/// file when it arrives is what travels.
pub fn compose_packet(existing: Option<&str>, pan_description: &str) -> String {
    let mut out = String::with_capacity(2048);
    out.push_str("<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n");
    out.push_str("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n");
    out.push_str("  <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n");
    if let Some(prev) = existing {
        for (pan_authored, elem) in split_descriptions(prev) {
            if !pan_authored {
                out.push_str("    ");
                out.push_str(elem.trim());
                out.push('\n');
            }
        }
    }
    out.push_str(pan_description);
    out.push_str("  </rdf:RDF>\n");
    out.push_str("</x:xmpmeta>\n");
    out.push_str("<?xpacket end=\"w\"?>");
    out
}

/// What the XMP a file ARRIVED with says, as typed quads, read with the real
/// RDF/XML parser: `rdf:about=""` resolves to `media_iri` (facts about this
/// object), named subjects (a producer's Moment, a region) stay themselves,
/// `rdf:datatype` survives. Pan's own block from a previous store is left
/// out (its identity is that store's, not this object's), and so is any
/// stray pan:/git-lex: predicate.
///
/// A packet that is not well-formed RDF/XML is an error — the caller refuses
/// the file (the same rule as for the copia block: reject malformed, never
/// repair, never store what the graph cannot say). No `<rdf:RDF>` at all is
/// also an error: an XMP chunk with no RDF is not XMP.
pub fn load_packet_statements(
    packet: &str,
    media_iri: &str,
    addr: &crate::Addresses,
) -> Result<Vec<oxigraph::model::Quad>> {
    let all = parse_producer_quads(packet, media_iri)?;
    // Pan's own Description is already out. What is left out here is only
    // what must never travel between stores: pan: vocabulary (a previous
    // store's paths and records) and a git-lex:id some older writer put in
    // the file (identity of that store, never this object's). Everything else a
    // producer asserts loads as written — Pan builds no rules around what a
    // particular producer happens to send; a wrong subject
    // in a producer's block is the producer's to fix.
    let kept: Vec<oxigraph::model::Quad> = all
        .into_iter()
        .filter(|q| producer_predicate_allowed(q.predicate.as_str()))
        .collect();
    Ok(finish_producer_quads(kept, addr))
}

/// Statements a producer adds to an image that is ALREADY stored: the same
/// RDF/XML it would have written into the file before delivery, one or more
/// `<rdf:Description>` elements (a bare fragment, or a whole `<rdf:RDF>`),
/// read with the same rules as an arriving file. Returns the quads for the
/// graph and the Description elements verbatim, for the file. Unlike an
/// arriving file, a statement Pan would drop is refused here, by name: a
/// deliberate write that lands nowhere must not look like it landed.
pub fn load_fragment_statements(
    fragment: &str,
    media_iri: &str,
    addr: &crate::Addresses,
) -> Result<(Vec<oxigraph::model::Quad>, Vec<String>)> {
    let packet = if find_rdf_open(fragment).is_some() {
        fragment.to_string()
    } else {
        format!(
            "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">{fragment}</rdf:RDF></x:xmpmeta>"
        )
    };
    let descriptions: Vec<String> = {
        let parts = split_descriptions(&packet);
        if parts.is_empty() {
            return Err(anyhow!(
                "XMP to add has no rdf:Description element; send one or more, as a producer writes them into the file"
            ));
        }
        if parts.iter().any(|(pan_authored, _)| *pan_authored) {
            return Err(anyhow!(
                "XMP to add contains Pan's own Description (one naming a pan Image identity); only a producer's statements may be added"
            ));
        }
        parts.into_iter().map(|(_, e)| e.trim().to_string()).collect()
    };
    let all = parse_producer_quads(&packet, media_iri)?;
    let mut refused: Vec<String> = all
        .iter()
        .map(|q| q.predicate.as_str().to_string())
        .filter(|p| !producer_predicate_allowed(p))
        .collect();
    refused.sort();
    refused.dedup();
    if !refused.is_empty() {
        return Err(anyhow!(
            "XMP to add carries {} that a producer may not write (pan: fields other than pan:relatedToId, pan:mediaCreatedDate, pan:renderRequestDate, pan:punctumSteered, pan:renderModel and pan:renderPrompt are Pan's own); nothing was added",
            refused.join(", ")
        ));
    }
    if all.is_empty() {
        return Err(anyhow!("XMP to add says nothing: no statement in it; nothing was added"));
    }
    Ok((finish_producer_quads(all, addr), descriptions))
}

/// Every statement in a packet's producer Descriptions (Pan's own left out),
/// parsed with the real RDF/XML parser, `rdf:about=""` resolving to the
/// media IRI. The WHOLE element is validated first, as written, so a
/// Description that never closes is an error rather than a silent "none".
fn parse_producer_quads(packet: &str, media_iri: &str) -> Result<Vec<oxigraph::model::Quad>> {
    let packet = &canonical_addresses(packet);
    let (s, e) = match (find_rdf_open(packet), packet.rfind("</rdf:RDF>")) {
        (Some(s), Some(e)) if e > s => (s, e + "</rdf:RDF>".len()),
        _ => return Err(anyhow!("XMP packet has no rdf:RDF element")),
    };
    // Root tag with every namespace declared anywhere in the element hoisted
    // onto it, so a Description can be dropped without losing a binding.
    let hoisted = hoist_namespaces(&packet[s..e]);
    Store::new()
        .context("scratch store")?
        .load_from_reader(
            oxigraph::io::RdfParser::from_format(RdfFormat::RdfXml)
                .with_base_iri(media_iri)
                .map_err(|e| anyhow!("base IRI: {e}"))?,
            hoisted.as_bytes(),
        )
        .map_err(|e| anyhow!("XMP in the file is not valid RDF/XML: {e}"))?;
    let Some(root_end) = hoisted.find('>') else {
        return Err(anyhow!("XMP packet: unterminated rdf:RDF tag"));
    };
    let root_tag = &hoisted[..=root_end];
    let mut body = String::new();
    for (pan_authored, elem) in split_descriptions(&hoisted) {
        if !pan_authored {
            body.push_str(&elem);
            body.push('\n');
        }
    }
    let rebuilt = format!("{root_tag}{body}</rdf:RDF>");
    let store = Store::new().context("scratch store")?;
    store
        .load_from_reader(
            oxigraph::io::RdfParser::from_format(RdfFormat::RdfXml)
                .with_base_iri(media_iri)
                .map_err(|e| anyhow!("base IRI: {e}"))?,
            rebuilt.as_bytes(),
        )
        .map_err(|e| anyhow!("XMP in the file is not valid RDF/XML: {e}"))?;
    store
        .iter()
        .collect::<std::result::Result<_, _>>()
        .context("read packet quads")
}

/// The pan: fields a producer may write: pan:relatedToId (a producer sends
/// pan:relatedToId=<copia/Moment/id>) and pan:mediaCreatedDate (when the
/// media was made is the producer's to say). Every other
/// pan: statement from a producer is a previous store's and stays out, and
/// so does a git-lex:id (identity of that store, never this object's).
fn producer_predicate_allowed(p: &str) -> bool {
    let git_lex_id = format!("{}id", crate::config::GIT_LEX_NS);
    // pan:renderRequestDate is a third: when the render was requested is
    // the producer's to say. So is pan:punctumSteered: only the renderer
    // knows whether Punctum steered the render (per goodlux), and which
    // model ran (pan:renderModel), and the prompt it was sent
    // (pan:renderPrompt).
    p == format!("{PAN_NS}relatedToId")
        || p == format!("{PAN_NS}mediaCreatedDate")
        || p == format!("{PAN_NS}renderRequestDate")
        || p == format!("{PAN_NS}punctumSteered")
        || p == format!("{PAN_NS}renderModel")
        || p == format!("{PAN_NS}renderPrompt")
        || !(p.starts_with(PAN_NS) || p == git_lex_id)
}

/// A reference written the git-lex way — `<copia/Moment/x>` as a field
/// value, exactly as frontmatter writes it — becomes the IRI in the graph,
/// so the join is an edge, not a string. The file keeps the text. Applies
/// to pan:relatedToId (Pan's field) and to git-lex:relatedToId (the
/// universal one) alike. A parsed packet has no graph of its own: what a
/// producer says lands in Pan's one named graph with everything else. A
/// reference resolves against the store's root: `<copia/Moment/x>` is the
/// Moment of the soul the store belongs to.
fn finish_producer_quads(
    quads: Vec<oxigraph::model::Quad>,
    addr: &crate::Addresses,
) -> Vec<oxigraph::model::Quad> {
    let pan_related_to = format!("{PAN_NS}relatedToId");
    let git_lex_related_to = format!("{}relatedToId", crate::config::GIT_LEX_NS);
    let steered = format!("{PAN_NS}punctumSteered");
    quads
        .into_iter()
        .map(|q| {
            // A date is an xsd:dateTime in the graph, never text. XMP
            // carries the producer's dates as plain text,
            // so the declared type is put on here, the one place every
            // arriving statement passes. The text is left as it came: the
            // caller's RFC3339 check still refuses what is not a date.
            let p = q.predicate.as_str();
            let is_date = crate::TYPED_DATES
                .iter()
                .any(|local| p.strip_prefix(PAN_NS) == Some(*local));
            match (&q.object, is_date) {
                (Term::Literal(lit), true) => oxigraph::model::Quad::new(
                    q.subject.clone(),
                    q.predicate.clone(),
                    crate::date_literal(lit.value()),
                    q.graph_name.clone(),
                ),
                // A flag written as bare text in the packet is still the
                // xsd:boolean the ontology declares.
                (Term::Literal(lit), false)
                    if p == steered && matches!(lit.value(), "true" | "false") =>
                {
                    oxigraph::model::Quad::new(
                        q.subject.clone(),
                        q.predicate.clone(),
                        oxigraph::model::Literal::new_typed_literal(
                            lit.value(),
                            oxigraph::model::vocab::xsd::BOOLEAN,
                        ),
                        q.graph_name.clone(),
                    )
                }
                _ => q,
            }
        })
        .map(|q| {
            let p = q.predicate.as_str();
            if p != pan_related_to && p != git_lex_related_to {
                return q;
            }
            let Term::Literal(lit) = &q.object else {
                return q;
            };
            match addr.iri_from_bracket(lit.value())
                .and_then(|iri| oxigraph::model::NamedNode::new(iri).ok())
            {
                Some(node) => oxigraph::model::Quad::new(
                    q.subject.clone(),
                    q.predicate.clone(),
                    node,
                    q.graph_name.clone(),
                ),
                None => q,
            }
        })
        // A producer that still writes full addresses in the shape with no
        // squad and user is naming this store's things; they are stored in
        // the store's own shape, never beside it in another.
        .map(|q| {
            let own = |n: &oxigraph::model::NamedNode| {
                oxigraph::model::NamedNode::new(addr.own_form(n.as_str())).unwrap_or_else(|_| n.clone())
            };
            let subject = match &q.subject {
                oxigraph::model::NamedOrBlankNode::NamedNode(n) => own(n).into(),
                other => other.clone(),
            };
            let object = match &q.object {
                Term::NamedNode(n) => own(n).into(),
                other => other.clone(),
            };
            oxigraph::model::Quad::new(subject, q.predicate, object, addr.graph())
        })
        .collect()
}

// ── Packet reading — the REAL RDF parser ────────────────────────────────────

/// One object of a fact, preserving whether it was an IRI or a literal — so
/// `rdf:type` and other IRI-valued predicates survive ingest as IRIs rather
/// than degrading to string literals (a round-trip corruption).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjTerm {
    Iri(String),
    Literal(String),
}

impl ObjTerm {
    pub fn value(&self) -> &str {
        match self {
            ObjTerm::Iri(s) | ObjTerm::Literal(s) => s,
        }
    }
    pub fn is_iri(&self) -> bool {
        matches!(self, ObjTerm::Iri(_))
    }
}

/// The facts read for one subject in a packet. `subject: None` is the root
/// Description (no rdf:about, or rdf:about="" — facts about the media object
/// itself); `Some(iri)` is a named sub-subject (region etc.).
#[derive(Debug, Clone)]
pub struct ParsedSubject {
    pub subject: Option<String>,
    /// Full-IRI predicate → object terms (a Bag/Seq flattens to its members,
    /// in order; IRI objects keep their IRI-ness).
    pub facts: Vec<(String, Vec<ObjTerm>)>,
    /// Nested structs (`rdf:parseType="Resource"`), keyed by the predicate
    /// pointing at them: one inner list per struct, each a list of its fields.
    /// This is where an enrichment reference bag arrives — a predicate with
    /// several structured members, none of which is a plain literal.
    pub structs: StructBags,
}

/// Struct-valued predicates of one subject: for each predicate, the structs
/// it points at, each struct a list of its (field IRI, value) pairs.
pub type StructBags = Vec<(String, Vec<Vec<(String, ObjTerm)>>)>;

/// Parse an XMP packet with oxigraph's real RDF/XML parser.
///
/// One block per Description, subject-scoped so region sub-subjects never
/// clobber the root. A real parser, not a regex: namespaces, attribute
/// forms, CDATA, and foreign writers all behave.
///
/// `rdf:Bag`/`rdf:Seq` containers are flattened to their member values in
/// order. Predicates come back as full IRIs (namespace expansion is the
/// parser's job, not a prefix-map lookup).
pub fn parse_packet(packet: &str) -> Result<Vec<ParsedSubject>> {
    let packet = &canonical_addresses(packet);
    // The packet wraps <rdf:RDF> in <?xpacket?> + <x:xmpmeta>; oxigraph wants
    // bare RDF/XML, so slice the rdf:RDF element out. Match on the FULL tag
    // (with its `<` and a following space or `>`) so an rdf:RDF string sitting
    // inside a literal value can't fool the slice.
    let start =
        find_rdf_open(packet).ok_or_else(|| anyhow!("XMP packet has no <rdf:RDF> element"))?;
    let end = packet
        .rfind("</rdf:RDF>")
        .ok_or_else(|| anyhow!("XMP packet has no </rdf:RDF> close"))?
        + "</rdf:RDF>".len();
    if end <= start {
        return Err(anyhow!("XMP packet <rdf:RDF> close precedes its open"));
    }
    let rdf_xml = hoist_namespaces(&packet[start..end]);
    let rdf_xml = sanitize_about_iris(&rdf_xml);

    let store = Store::new().context("in-memory store for XMP parse")?;
    // Give the RDF/XML parser a base IRI: an empty rdf:about="" resolves
    // against it, so the standard Adobe root Description (rdf:about="") no
    // longer errors and is recognizable as the root by matching this base.
    store
        .load_from_reader(
            // XMP_BASE is a literal absolute IRI; with_base_iri cannot fail on it.
            oxigraph::io::RdfParser::from_format(RdfFormat::RdfXml)
                .with_base_iri(XMP_BASE)
                .unwrap(),
            rdf_xml.as_bytes(),
        )
        .context("parse XMP RDF/XML")?;

    // ── First pass: index container membership and container-typed nodes. ──
    // A container node (rdf:Bag/Seq/Alt) carries rdf:_N members; we flatten
    // those to an ordered value list keyed by the container's node id.
    let mut container_members: HashMap<String, Vec<(u32, ObjTerm)>> = HashMap::new();
    let mut container_nodes: HashSet<String> = HashSet::new();
    let type_pred = format!("{RDF_NS}type");
    for quad in store.iter() {
        let quad = quad.context("XMP quad (container pass)")?;
        let subj_key = subject_key(&quad.subject);
        let pred = quad.predicate.as_str();
        if let Some(n) = pred.strip_prefix(RDF_NS).and_then(|l| l.strip_prefix('_')) {
            if let Ok(n) = n.parse::<u32>() {
                container_members
                    .entry(subj_key.clone())
                    .or_default()
                    .push((n, obj_term(&quad.object)));
                container_nodes.insert(subj_key);
                continue;
            }
        }
        if pred == type_pred {
            if let Term::NamedNode(t) = &quad.object {
                if matches!(
                    t.as_str(),
                    _ if t.as_str().starts_with(RDF_NS)
                        && matches!(t.as_str().strip_prefix(RDF_NS), Some("Bag" | "Seq" | "Alt"))
                ) {
                    container_nodes.insert(subj_key);
                }
            }
        }
    }

    // ── Second pass: gather facts per TOP-LEVEL subject. ──
    // Top-level = a named subject (rdf:about IRI) OR the base IRI (the empty
    // rdf:about="" root Description). Container nodes and other blank nodes are
    // NOT subjects — a fact whose object is such a node is resolved inline:
    //   - container node  → flatten to its ordered members
    //   - other blank node → a nested struct; skip it rather than emit a
    //     blank-node label as a garbage literal (the fabricated-fact bug).
    let mut by_subject: HashMap<Option<String>, Vec<(String, Vec<ObjTerm>)>> = HashMap::new();
    for quad in store.iter() {
        let quad = quad.context("XMP quad (fact pass)")?;
        let subj_key = subject_key(&quad.subject);
        // Only real subjects surface. Blank/container nodes are inlined, never
        // their own ParsedSubject.
        let subject_out: Option<String> = match &quad.subject {
            oxigraph::model::NamedOrBlankNode::NamedNode(n) => {
                if n.as_str() == XMP_BASE {
                    None // the empty-about root Description = the media object
                } else {
                    Some(n.as_str().to_string())
                }
            }
            // Blank-node subject: skip unless it's a container we already
            // flattened at its referencing predicate.
            oxigraph::model::NamedOrBlankNode::BlankNode(_) => continue,
        };

        let pred = quad.predicate.as_str();
        // rdf:_N and container rdf:type were consumed in pass one.
        if pred
            .strip_prefix(RDF_NS)
            .and_then(|l| l.strip_prefix('_'))
            .and_then(|n| n.parse::<u32>().ok())
            .is_some()
        {
            continue;
        }

        let values: Vec<ObjTerm> = match &quad.object {
            Term::BlankNode(b) => {
                let key = format!("_:{}", b.as_str());
                match container_members.get(&key) {
                    Some(members) => {
                        let mut m = members.clone();
                        m.sort_by_key(|(n, _)| *n);
                        m.into_iter().map(|(_, v)| v).collect()
                    }
                    // A non-container blank node = nested struct. Drop it: we
                    // do NOT fabricate a fact whose value is a blank-node label.
                    None => continue,
                }
            }
            other => vec![obj_term(other)],
        };
        let _ = subj_key; // (kept for parity with the container pass keys)
        by_subject
            .entry(subject_out)
            .or_default()
            .push((pred.to_string(), values));
    }

    // ── Third pass: nested structs (rdf:parseType="Resource"). ──
    // A struct is a blank node with ordinary predicates — Pan's own `pan:image`
    // wrapper, and each `rdf:li` inside an enrichment reference bag. Pass two
    // deliberately drops blank-node values rather than fabricating a fact whose
    // value is a node label; here we recover their CONTENTS, which is the only
    // way an image's own identity block survives a read.
    let mut struct_facts: HashMap<String, Vec<(String, ObjTerm)>> = HashMap::new();
    for quad in store.iter() {
        let quad = quad.context("XMP quad (struct pass)")?;
        let key = subject_key(&quad.subject);
        if !key.starts_with("_:") || container_nodes.contains(&key) {
            continue;
        }
        let pred = quad.predicate.as_str();
        if pred == type_pred
            || pred
                .strip_prefix(RDF_NS)
                .and_then(|l| l.strip_prefix('_'))
                .and_then(|n| n.parse::<u32>().ok())
                .is_some()
        {
            continue;
        }
        // A struct field whose value is itself a container (a nested reference
        // bag) is reported through `structs` on the OWNING subject below; here
        // we keep only the scalar fields.
        if let Term::BlankNode(_) = &quad.object {
            continue;
        }
        struct_facts
            .entry(key)
            .or_default()
            .push((pred.to_string(), obj_term(&quad.object)));
    }

    // Attach struct values to whoever points at them, and HOIST Pan's own
    // `pan:image` wrapper onto the media subject: the wrapper exists to give
    // flat viewers readable labels, and must not become a level of indirection
    // for anything reading the facts back.
    let image_pred = format!("{PAN_NS}image");
    // Owner key: None = the media object (rdf:about=""), Some(iri) = a named
    // subject, Some("_:x") = a struct node (the `pan:image` wrapper owns the
    // reference bags, so it must be a valid owner or its contents vanish).
    let mut structs_by_subject: HashMap<Option<String>, StructBags> = HashMap::new();
    for quad in store.iter() {
        let quad = quad.context("XMP quad (struct-attach pass)")?;
        let owner: Option<String> = match &quad.subject {
            oxigraph::model::NamedOrBlankNode::NamedNode(n) if n.as_str() == XMP_BASE => None,
            oxigraph::model::NamedOrBlankNode::NamedNode(n) => Some(n.as_str().to_string()),
            oxigraph::model::NamedOrBlankNode::BlankNode(b) => Some(format!("_:{}", b.as_str())),
        };
        let Term::BlankNode(b) = &quad.object else {
            continue;
        };
        let key = format!("_:{}", b.as_str());
        let pred = quad.predicate.as_str().to_string();

        if let Some(fields) = struct_facts.get(&key) {
            if pred == image_pred {
                // Hoist: the wrapper's fields are the media object's own facts.
                let entry = by_subject.entry(owner.clone()).or_default();
                for (p, v) in fields {
                    entry.push((p.clone(), vec![v.clone()]));
                }
            } else {
                structs_by_subject
                    .entry(owner.clone())
                    .or_default()
                    .push((pred.clone(), vec![fields.clone()]));
            }
        }

        // A container of structs (an enrichment reference bag): collect every
        // member's fields under the referencing predicate.
        if container_nodes.contains(&key) {
            let members: Vec<Vec<(String, ObjTerm)>> = container_members
                .get(&key)
                .map(|m| {
                    let mut m = m.clone();
                    m.sort_by_key(|(n, _)| *n);
                    m.into_iter()
                        .filter_map(|(_, t)| match t {
                            ObjTerm::Literal(ref l) => struct_facts.get(&format!("_:{l}")).cloned(),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !members.is_empty() {
                structs_by_subject
                    .entry(owner.clone())
                    .or_default()
                    .push((pred, members));
            }
        }
    }

    // Hoisted `pan:image` fields may include reference bags; those were
    // attached to the blank wrapper, so re-home them onto the media subject.
    if let Some(wrapper_key) = store
        .iter()
        .filter_map(|q| q.ok())
        .find(|q| q.predicate.as_str() == image_pred)
        .and_then(|q| match q.object {
            Term::BlankNode(b) => Some(format!("_:{}", b.as_str())),
            _ => None,
        })
    {
        if let Some(inner) = structs_by_subject.remove(&Some(wrapper_key)) {
            structs_by_subject.entry(None).or_default().extend(inner);
        }
    }

    let mut out: Vec<ParsedSubject> = by_subject
        .into_iter()
        .map(|(subject, mut facts)| {
            facts.sort_by(|a, b| a.0.cmp(&b.0));
            let mut structs = structs_by_subject.remove(&subject).unwrap_or_default();
            structs.sort_by(|a, b| a.0.cmp(&b.0));
            ParsedSubject {
                subject,
                facts,
                structs,
            }
        })
        .collect();
    // Root (None) first, then named subjects in stable order.
    out.sort_by(|a, b| a.subject.cmp(&b.subject));
    Ok(out)
}

/// The synthetic base IRI the RDF/XML parser resolves rdf:about="" against.
/// A root Description with an empty about becomes THIS subject; we map it back
/// to `None` (= the media object itself). Never stored — a parse-time marker
/// only (kept in the pan namespace family; no urn: anywhere in Pan).
const XMP_BASE: &str = "https://subtexture.org/ontology/pan/xmp-root";

/// Re-declare every namespace prefix the packet defines onto the `<rdf:RDF>`
/// element, so a prefix declared inside one element is usable by its SIBLINGS.
///
/// Why this exists: the predecessor store wrote `xmlns:copia=` on the root
/// `<rdf:Description>` only, then used `copia:` in the sibling Descriptions
/// that carry regions and poses. XML scopes a declaration to the element it appears on and that
/// element's descendants — siblings are NOT covered — so those packets are
/// strictly malformed. Lenient tools (exiftool) accept them; a real RDF parser
/// refuses the whole document, which would mean importing a legacy image with
/// NO metadata at all rather than with all of it.
///
/// The repair invents nothing: it collects the declarations the document
/// itself makes and widens their scope to the whole document. A prefix bound
/// to two different namespaces in one packet is genuinely ambiguous, so it is
/// left exactly as written and the parser's own error stands.
fn hoist_namespaces(rdf_xml: &str) -> String {
    let mut bindings: HashMap<String, String> = HashMap::new();
    let mut conflicted: HashSet<String> = HashSet::new();

    let bytes = rdf_xml.as_bytes();
    let mut i = 0;
    while let Some(rel) = rdf_xml[i..].find("xmlns:") {
        let at = i + rel;
        let after = at + "xmlns:".len();
        let Some(eq) = rdf_xml[after..].find('=') else {
            break;
        };
        let prefix = &rdf_xml[after..after + eq];
        if prefix.is_empty()
            || !prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            i = after;
            continue;
        }
        let vstart = after + eq + 1;
        let quote = match bytes.get(vstart) {
            Some(b'"') => '"',
            Some(b'\'') => '\'',
            _ => {
                i = after;
                continue;
            }
        };
        let Some(vend) = rdf_xml[vstart + 1..].find(quote) else {
            break;
        };
        let ns = &rdf_xml[vstart + 1..vstart + 1 + vend];
        match bindings.get(prefix) {
            Some(existing) if existing != ns => {
                conflicted.insert(prefix.to_string());
            }
            _ => {
                bindings.insert(prefix.to_string(), ns.to_string());
            }
        }
        i = vstart + 1 + vend;
    }

    // Nothing to widen if the root already declares everything.
    let Some(open_end) = rdf_xml.find('>') else {
        return rdf_xml.to_string();
    };
    let root_tag = &rdf_xml[..open_end];
    let mut additions = String::new();
    let mut names: Vec<&String> = bindings.keys().collect();
    names.sort();
    for prefix in names {
        if conflicted.contains(prefix) {
            continue;
        }
        if root_tag.contains(&format!("xmlns:{prefix}=")) {
            continue;
        }
        additions.push_str(&format!(" xmlns:{prefix}=\"{}\"", bindings[prefix]));
    }
    if additions.is_empty() {
        return rdf_xml.to_string();
    }
    format!("{}{}{}", root_tag, additions, &rdf_xml[open_end..])
}

/// Percent-encode spaces in rdf:about="..." IRIs so strict RDF/XML parsers don't fail
/// on legacy SAM3 descriptors like rdf:about="Sam3Region:tree trunk/01".
fn sanitize_about_iris(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(pos) = rest.find("rdf:about=") {
        out.push_str(&rest[..pos + "rdf:about=".len()]);
        let after = &rest[pos + "rdf:about=".len()..];
        if let Some(quote) = after.chars().next() {
            if quote == '"' || quote == '\'' {
                out.push(quote);
                let val_start = 1;
                if let Some(val_end) = after[val_start..].find(quote) {
                    let val = &after[val_start..val_start + val_end];
                    let sanitized = val.replace(' ', "%20");
                    out.push_str(&sanitized);
                    out.push(quote);
                    rest = &after[val_start + val_end + 1..];
                    continue;
                }
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Find the real `<rdf:RDF` element open (followed by whitespace or `>`), not
/// a literal that merely contains the substring.
fn find_rdf_open(s: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(rel) = s[from..].find("<rdf:RDF") {
        let idx = from + rel;
        let after = s[idx + "<rdf:RDF".len()..].chars().next();
        if matches!(after, Some(c) if c.is_whitespace() || c == '>') {
            return Some(idx);
        }
        from = idx + "<rdf:RDF".len();
    }
    None
}

fn subject_key(s: &oxigraph::model::NamedOrBlankNode) -> String {
    match s {
        oxigraph::model::NamedOrBlankNode::NamedNode(n) => n.as_str().to_string(),
        oxigraph::model::NamedOrBlankNode::BlankNode(b) => format!("_:{}", b.as_str()),
    }
}

fn obj_term(t: &Term) -> ObjTerm {
    match t {
        Term::Literal(l) => ObjTerm::Literal(l.value().to_string()),
        Term::NamedNode(n) => {
            // The base IRI leaking into an object position (rare) is treated as
            // a plain reference to the root; keep it as an IRI verbatim.
            ObjTerm::Iri(n.as_str().to_string())
        }
        Term::BlankNode(b) => ObjTerm::Literal(b.as_str().to_string()),
        _ => ObjTerm::Literal(t.to_string()),
    }
}

// ── Image hash ─────────────────────────────────────────────────────────────

/// `sha256` of everything in a PNG except its XMP.
///
/// The file is read as the blocks it is made of, the XMP block is left out,
/// and every remaining block goes into the hash as it sits on disk: the
/// header, the pixel data, the palette, the transparency, the colour
/// profile, the render chunk a generator wrote, every other text block, in
/// file order. Nothing is decoded and nothing is normalised.
///
/// The XMP is the one exclusion because Pan writes it. Pan rewrites that
/// block every time a stage finishes, and a hash that changed each time Pan
/// touched its own metadata would say nothing about the picture. Leaving it
/// out means the hash is fixed from the moment the file is stored.
///
/// NOT an identity. Identity is `pan:id`, assigned once at ingest. This says
/// whether two files hold the same thing — the same picture arriving again
/// under another name, from another store, or shared back.
///
/// Recorded in the graph and in the file as `pan:imageSha256Hash`
/// (pan.ttl 0.4.17).
pub fn image_sha256(png_bytes: &[u8]) -> Result<String> {
    let chunks = crate::pngchunk::read_chunks(png_bytes).context("image hash: read PNG chunks")?;
    let mut h = Sha256::new();
    for c in chunks.iter().filter(|c| !c.is_xmp()) {
        h.update(c.kind);
        h.update(&c.data);
    }
    Ok(format!("sha256:{:x}", h.finalize()))
}

/// True if the bytes start with the PNG signature.
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[0..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Test helper: a packet with only the identity block filled in.
    fn simple_packet(id: &str, media: &str, created: &str) -> String {
        build_packet(&ImagePacket {
            iri: format!("https://subtexture.org/pan/Image/{id}"),
            created_date: created.into(),
            fields: vec![("mediaPath".into(), FieldValue::Scalar(media.into()))],
            ..Default::default()
        }, &crate::Addresses::unscoped())
    }

    /// Encode a tiny RGB PNG for tests.
    pub(crate) fn make_test_png(w: u32, h: u32, seed: u8) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let px: Vec<u8> = (0..w * h * 3)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
                .collect();
            writer.write_image_data(&px).unwrap();
            writer.finish().unwrap();
        }
        out
    }

    #[test]
    fn stamp_preserves_pixels() {
        // THE invariant: a metadata edit never touches the image.
        let png = make_test_png(16, 16, 7);
        let hash_before = image_sha256(&png).unwrap();
        let packet = simple_packet("abc123xy", "media/image/x.png", "2026-07-15T00:00:00Z");
        let stamped = write_packet_into_png_bytes(&png, &packet).unwrap();
        let hash_after = image_sha256(&stamped).unwrap();
        assert_eq!(hash_before, hash_after, "stamping changed the pixels");
        assert_ne!(png, stamped, "file bytes should differ (packet embedded)");
    }

    fn get<'a>(facts: &'a [(String, Vec<ObjTerm>)], iri: &str) -> Vec<&'a ObjTerm> {
        facts
            .iter()
            .find(|(p, _)| p == iri)
            .map(|(_, v)| v.iter().collect())
            .unwrap_or_default()
    }
    fn vals(facts: &[(String, Vec<ObjTerm>)], iri: &str) -> Vec<String> {
        get(facts, iri)
            .into_iter()
            .map(|t| t.value().to_string())
            .collect()
    }

    /// A packet as a producer writes it into the file before Pan ever
    /// sees it: standard wrapping, one copia Description about the Moment.
    fn producer_packet(descriptions: &str) -> String {
        format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
             <x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
             <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n{descriptions}\n</rdf:RDF>\n\
             </x:xmpmeta>\n<?xpacket end=\"w\"?>"
        )
    }

    #[test]
    fn a_file_written_under_the_earlier_root_reads_as_one_written_now() {
        // The same packet twice: once as a file stamped before the move
        // carries it, once as it is written now. A producer's block and
        // Pan's own block, a namespace, an rdf:about, an rdf:resource and a
        // bracketed address all sit under the root.
        let written = |root: &str| {
            producer_packet(&format!(
                "<rdf:Description rdf:about=\"{root}copia/Moment/abcd2345efgh\" xmlns:copia=\"{root}ontology/copia/\" xmlns:pan=\"{root}ontology/pan/\">\n\
                   <copia:momentId>abcd2345efgh</copia:momentId>\n\
                   <copia:note>see {root}docs for more</copia:note>\n\
                   <rdf:type rdf:resource=\"{root}ontology/copia/Moment\"/>\n\
                 </rdf:Description>\n\
                 <rdf:Description rdf:about=\"\" xmlns:pan=\"{root}ontology/pan/\">\n\
                   <pan:relatedToId>&lt;{root}copia/Moment/abcd2345efgh&gt;</pan:relatedToId>\n\
                 </rdf:Description>\n\
                 <rdf:Description rdf:about=\"\" xmlns:pan=\"{root}ontology/pan/\">\n\
                   <pan:id>&lt;pan/Image/wxyz2345&gt;</pan:id>\n\
                   <pan:mediaPath>a/b.png</pan:mediaPath>\n\
                 </rdf:Description>"
            ))
        };
        let earlier = written(LEGACY_ROOT);
        let now = written(CURRENT_ROOT);
        // Running text is not an address and stays as the producer wrote it.
        let now = now.replace(
            &format!("see {CURRENT_ROOT}docs"),
            &format!("see {LEGACY_ROOT}docs"),
        );
        assert_eq!(canonical_addresses(&earlier), now);
        assert_eq!(canonical_addresses(&now), now);

        // Pan's own block is recognised in the earlier file, so it is
        // replaced on the next write and never kept as a producer's.
        let parts = split_descriptions(&earlier);
        assert_eq!(parts, split_descriptions(&now));
        assert_eq!(parts.iter().filter(|(pan_authored, _)| *pan_authored).count(), 1);

        // The statements loaded are the same, all under the current root.
        let image = "https://subtexture.org/pan/Image/wxyz2345";
        let addr = crate::Addresses::unscoped();
        let from_earlier = load_packet_statements(&earlier, image, &addr).unwrap();
        let from_now = load_packet_statements(&now, image, &addr).unwrap();
        let text = |qs: &[oxigraph::model::Quad]| {
            let mut v: Vec<String> = qs.iter().map(|q| q.to_string()).collect();
            v.sort();
            v
        };
        assert!(!from_earlier.is_empty());
        assert_eq!(text(&from_earlier), text(&from_now));
        assert!(from_earlier.iter().any(|q| q.predicate.as_str() == format!("{PAN_NS}relatedToId")));
        assert!(from_earlier.iter().all(|q| {
            !q.subject.to_string().contains(LEGACY_ROOT) && !q.predicate.as_str().contains(LEGACY_ROOT)
        }));
        assert_eq!(parse_packet(&earlier).unwrap().len(), parse_packet(&now).unwrap().len());

        // Written again, the file carries the current root.
        let rewritten = compose_packet(Some(&earlier), "<rdf:Description rdf:about=\"\"/>");
        assert!(!rewritten.contains(&format!("\"{LEGACY_ROOT}")));
    }

    #[test]
    fn packet_round_trips_through_real_parser() {
        // The file arrives with a producer's copia Description; Pan appends
        // its own block. Both must come back through the real parser, the
        // copia one untouched and typed.
        const COPIA: &str = "https://subtexture.org/ontology/copia/";
        let copia_block = format!(
            "<rdf:Description rdf:about=\"https://subtexture.org/copia/Moment/abcd2345efgh\" xmlns:copia=\"{COPIA}\" xmlns:git-lex=\"https://subtexture.org/ontology/git-lex/\">\n\
               <copia:momentId>abcd2345efgh</copia:momentId>\n\
               <copia:sceneMood>calm &amp; &lt;bright&gt;</copia:sceneMood>\n\
               <copia:genSteps rdf:datatype=\"http://www.w3.org/2001/XMLSchema#integer\">12</copia:genSteps>\n\
               <git-lex:createdDate rdf:datatype=\"http://www.w3.org/2001/XMLSchema#dateTime\">2026-09-03T23:54:18-07:00</git-lex:createdDate>\n\
               <copia:sceneObjects><rdf:Bag><rdf:li>wolf</rdf:li><rdf:li>forest</rdf:li></rdf:Bag></copia:sceneObjects>\n\
             </rdf:Description>"
        );
        let arrived = producer_packet(&copia_block);
        let quads =
            load_packet_statements(&arrived, "https://subtexture.org/pan/Image/abc123xy", &crate::Addresses::unscoped()).unwrap();
        assert!(quads.len() >= 5);
        assert!(
            quads.iter().any(|q| q.predicate.as_str() == "https://subtexture.org/ontology/git-lex/createdDate"),
            "a producer's git-lex:createdDate on its own subject is declared vocabulary and must load"
        );
        let steps = quads
            .iter()
            .find(|q| q.predicate.as_str() == format!("{COPIA}genSteps"))
            .expect("genSteps loaded");
        assert!(
            steps.object.to_string().contains("XMLSchema#integer"),
            "rdf:datatype survives the real parser: {}",
            steps.object
        );

        let pan_desc = build_pan_description(&ImagePacket {
            iri: "https://subtexture.org/pan/Image/abc123xy".into(),
            created_date: "2026-09-04T01:00:00-07:00".into(),
            fields: vec![(
                "mediaPath".into(),
                FieldValue::Scalar("image/2026/09/04/abc123xy.png".into()),
            )],
            thumbnail: Some(ThumbRef {
                id: "th1umb01".into(),
                path: "image/img/jpg/2026/09/04/abc123xy_512.jpg".into(),
                width: 341,
                height: 512,
                produced_date: "2026-09-04T00:00:00-07:00".into(),
            }),
            ..Default::default()
        }, &crate::Addresses::unscoped());
        let packet = compose_packet(Some(&arrived), &pan_desc);
        assert!(
            packet.contains(&copia_block),
            "the producer's Description is carried verbatim"
        );
        let parsed = parse_packet(&packet).unwrap();
        let root = parsed
            .iter()
            .find(|p| p.subject.is_none())
            .expect("root block");
        assert_eq!(
            vals(&root.facts, "https://subtexture.org/ontology/pan/mediaPath"),
            vec!["image/2026/09/04/abc123xy.png"]
        );
        let moment = parsed
            .iter()
            .find(|p| p.subject.as_deref() == Some("https://subtexture.org/copia/Moment/abcd2345efgh"))
            .expect("copia Description is its own subject");
        assert_eq!(
            vals(&moment.facts, &format!("{COPIA}sceneMood")),
            vec!["calm & <bright>"]
        );
        assert_eq!(
            vals(&moment.facts, &format!("{COPIA}sceneObjects")),
            vec!["wolf", "forest"]
        );

        // A rewrite keeps the copia Description and re-authors only Pan's.
        let again = compose_packet(Some(&packet), &pan_desc);
        let parts = split_descriptions(&again);
        assert_eq!(
            parts.iter().filter(|(pan, _)| *pan).count(),
            1,
            "exactly one pan block"
        );
        assert_eq!(
            parts.iter().filter(|(pan, _)| !*pan).count(),
            1,
            "the copia block survives"
        );

        // Reading the rewritten packet back skips Pan's own block: a previous
        // store's identity is not a fact about the next store's object.
        let back = load_packet_statements(&again, "https://subtexture.org/pan/Image/next", &crate::Addresses::unscoped()).unwrap();
        assert!(
            back.iter()
                .all(|q| !q.predicate.as_str().starts_with(PAN_NS)),
            "no pan: predicates read back"
        );
        assert!(
            back.iter()
                .any(|q| q.predicate.as_str() == format!("{COPIA}momentId")),
            "copia facts read back"
        );
    }

    #[test]
    fn pan_related_to_id_from_a_producer_is_the_one_pan_field_let_through() {
        // A producer's line, `pan:relatedToId=<copia/Moment/id>`, sits
        // on the "this file" Description, in Pan's namespace. Every other pan:
        // statement from a producer still stays out.
        let arrived = producer_packet(
            "<rdf:Description rdf:about=\"\" xmlns:pan=\"https://subtexture.org/ontology/pan/\">\
               <pan:relatedToId>&lt;copia/Moment/abcd2345efgh-3-4&gt;</pan:relatedToId>\
               <pan:mediaPath>somewhere/else.png</pan:mediaPath>\
             </rdf:Description>",
        );
        let image = "https://subtexture.org/pan/Image/wxyz2345";
        let quads = load_packet_statements(&arrived, image, &crate::Addresses::unscoped()).unwrap();
        let edge = quads
            .iter()
            .find(|q| q.predicate.as_str() == "https://subtexture.org/ontology/pan/relatedToId")
            .expect("pan:relatedToId loaded");
        assert_eq!(edge.subject.to_string(), format!("<{image}>"));
        assert_eq!(
            edge.object.to_string(),
            "<https://subtexture.org/copia/Moment/abcd2345efgh-3-4>",
            "resolved to the IRI"
        );
        assert!(
            !quads
                .iter()
                .any(|q| q.predicate.as_str() == "https://subtexture.org/ontology/pan/mediaPath"),
            "a producer's pan:mediaPath is NOT a fact about this copy and stays out"
        );
    }

    #[test]
    fn a_producer_says_whether_punctum_steered_the_render() {
        let image = "https://subtexture.org/pan/Image/wxyz2345";
        let flag = |body: &str| {
            let arrived = producer_packet(&format!(
                "<rdf:Description rdf:about=\"\" xmlns:pan=\"https://subtexture.org/ontology/pan/\">{body}</rdf:Description>"
            ));
            load_packet_statements(&arrived, image, &crate::Addresses::unscoped())
                .unwrap()
                .into_iter()
                .find(|q| q.predicate.as_str() == "https://subtexture.org/ontology/pan/punctumSteered")
                .map(|q| q.object.to_string())
        };
        let boolean = "<http://www.w3.org/2001/XMLSchema#boolean>";
        assert_eq!(
            flag("<pan:punctumSteered rdf:datatype=\"http://www.w3.org/2001/XMLSchema#boolean\">true</pan:punctumSteered>"),
            Some(format!("\"true\"^^{boolean}")),
            "a typed flag loads as written"
        );
        assert_eq!(
            flag("<pan:punctumSteered>false</pan:punctumSteered>"),
            Some(format!("\"false\"^^{boolean}")),
            "a bare flag is typed as the boolean pan.ttl declares"
        );
    }

    #[test]
    fn a_producer_gives_the_prompt_and_it_is_kept_exactly() {
        let image = "https://subtexture.org/pan/Image/wxyz2345";
        let prompt = "  Line one, with <angle> & \"quotes\".\n\n\tIndented line: 夕暮れの港 \u{1F30A}\r\nlast line ends in spaces   ";
        let escaped = prompt
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\r', "&#13;");
        let arrived = producer_packet(&format!(
            "<rdf:Description rdf:about=\"\" xmlns:pan=\"https://subtexture.org/ontology/pan/\">\
               <pan:renderPrompt>{escaped}</pan:renderPrompt>\
             </rdf:Description>"
        ));
        let stored: Vec<String> = load_packet_statements(&arrived, image, &crate::Addresses::unscoped())
            .unwrap()
            .into_iter()
            .filter(|q| q.predicate.as_str() == "https://subtexture.org/ontology/pan/renderPrompt")
            .filter_map(|q| match q.object {
                Term::Literal(l) => Some(l.value().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(stored, vec![prompt.to_string()]);
    }

    #[test]
    fn a_producer_names_the_model_that_rendered_it() {
        let image = "https://subtexture.org/pan/Image/wxyz2345";
        let arrived = producer_packet(
            "<rdf:Description rdf:about=\"\" xmlns:pan=\"https://subtexture.org/ontology/pan/\">\
               <pan:renderModel>example_model_v1.safetensors</pan:renderModel>\
             </rdf:Description>",
        );
        let model = load_packet_statements(&arrived, image, &crate::Addresses::unscoped())
            .unwrap()
            .into_iter()
            .find(|q| q.predicate.as_str() == "https://subtexture.org/ontology/pan/renderModel")
            .map(|q| q.object.to_string());
        assert_eq!(model.as_deref(), Some("\"example_model_v1.safetensors\""));
    }

    #[test]
    fn related_to_id_in_bracket_form_becomes_an_edge() {
        // The universal form is resolved the same way.
        let arrived = producer_packet(
            "<rdf:Description rdf:about=\"\" xmlns:git-lex=\"https://subtexture.org/ontology/git-lex/\">\
               <git-lex:relatedToId>&lt;copia/Moment/abcd2345efgh-3-4&gt;</git-lex:relatedToId>\
             </rdf:Description>",
        );
        let image = "https://subtexture.org/pan/Image/wxyz2345";
        let quads = load_packet_statements(&arrived, image, &crate::Addresses::unscoped()).unwrap();
        let edge = quads
            .iter()
            .find(|q| q.predicate.as_str() == "https://subtexture.org/ontology/git-lex/relatedToId")
            .expect("relatedToId loaded");
        assert_eq!(
            edge.subject.to_string(),
            format!("<{image}>"),
            "about=\"\" is this image"
        );
        assert_eq!(
            edge.object.to_string(),
            "<https://subtexture.org/copia/Moment/abcd2345efgh-3-4>",
            "the bracket form is resolved to the IRI: an edge, not a string"
        );
        // Something that only looks like a reference stays what it was.
        assert_eq!(crate::Addresses::unscoped().iri_from_bracket("<not a ref>"), None);
        assert_eq!(crate::Addresses::unscoped().iri_from_bracket("<copia/Moment>"), None);
        assert_eq!(crate::Addresses::unscoped().iri_from_bracket("copia/Moment/x"), None);
    }

    #[test]
    fn malformed_packet_is_rejected() {
        let iri = "https://subtexture.org/pan/Image/x";
        assert!(
            load_packet_statements(&producer_packet("<rdf:Description><unclosed>"), iri, &crate::Addresses::unscoped()).is_err()
        );
        assert!(load_packet_statements("not xml at all", iri, &crate::Addresses::unscoped()).is_err());
        assert!(load_packet_statements("", iri, &crate::Addresses::unscoped()).is_err());
        // Well-formed but empty RDF is not an error: nothing to say is allowed.
        assert!(load_packet_statements(&producer_packet(""), iri, &crate::Addresses::unscoped())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn parses_standard_adobe_root_description() {
        // A real-world case: a packet whose root uses
        // rdf:about="" (standard Adobe/XMP form) must parse, not error.
        let packet = format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
             <x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
             <rdf:RDF xmlns:rdf=\"{RDF_NS}\">\n\
             <rdf:Description rdf:about=\"\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\n\
             <dc:title>Hello</dc:title>\n\
             </rdf:Description>\n\
             </rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>"
        );
        let parsed = parse_packet(&packet).unwrap();
        let root = parsed
            .iter()
            .find(|p| p.subject.is_none())
            .expect("empty-about = root");
        assert_eq!(
            vals(&root.facts, "http://purl.org/dc/elements/1.1/title"),
            vec!["Hello"]
        );
    }

    #[test]
    fn stamp_replaces_prior_xmp_and_preserves_other_text() {
        let png = make_test_png(8, 8, 1);
        let p1 = simple_packet("oldid111", "a.png", "2026-01-01T00:00:00Z");
        let s1 = write_packet_into_png_bytes(&png, &p1).unwrap();
        let p2 = simple_packet("newid222", "b.png", "2026-01-02T00:00:00Z");
        let s2 = write_packet_into_png_bytes(&s1, &p2).unwrap();
        let packet = read_xmp_packet_from_bytes(&s2)
            .unwrap()
            .expect("xmp present");
        assert!(packet.contains("newid222"), "new packet wins");
        assert!(!packet.contains("oldid111"), "old packet fully replaced");
    }

    #[test]
    fn is_png_detects() {
        assert!(is_png(&make_test_png(1, 1, 0)));
        assert!(!is_png(b"\xFF\xD8\xFF jpeg-ish"));
    }
}

#[cfg(test)]
mod legacy_tests {
    use super::*;

    /// The predecessor store's defect, reproduced: `xmlns:copia` declared on the
    /// root Description only, then used by a SIBLING Description. Strictly
    /// malformed; lenient readers accept it. If Pan refused these, importing a
    /// legacy image would silently yield an image with no metadata rather than
    /// one with all of it.
    const LEGACY_SHAPE: &str = r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description rdf:about="" xmlns:copia="https://subtexture.org/ontology/copia/">
      <copia:caption>a wolf</copia:caption>
    </rdf:Description>
  <rdf:Description rdf:about="Sam3Region:wolf/01">
    <rdf:type rdf:resource="https://subtexture.org/ontology/copia/Sam3Region"/>
    <copia:regionDescriptor>wolf</copia:regionDescriptor>
    <copia:regionScore>0.91</copia:regionScore>
  </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;

    #[test]
    fn out_of_scope_prefix_is_repaired_not_refused() {
        let parsed = parse_packet(LEGACY_SHAPE).expect("legacy packet must parse");
        let root = parsed.iter().find(|p| p.subject.is_none()).expect("root");
        assert!(
            root.facts
                .iter()
                .any(|(p, v)| p.ends_with("caption") && v.iter().any(|t| t.value() == "a wolf")),
            "root facts survive"
        );
        let region = parsed
            .iter()
            .find(|p| p.subject.as_deref() == Some("Sam3Region:wolf/01"))
            .expect("the sibling Description must parse, not sink the document");
        assert!(
            region
                .facts
                .iter()
                .any(|(p, v)| p.ends_with("regionDescriptor")
                    && v.iter().any(|t| t.value() == "wolf")),
            "region facts survive"
        );
    }

    #[test]
    fn a_prefix_bound_two_ways_is_left_alone() {
        // Genuine ambiguity must not be silently resolved in our favour.
        let ambiguous = LEGACY_SHAPE.replace(
            r#"<rdf:Description rdf:about="Sam3Region:wolf/01">"#,
            r#"<rdf:Description rdf:about="Sam3Region:wolf/01" xmlns:copia="https://example.com/other/">"#,
        );
        // The second binding is in scope where it is used, so this parses; the
        // point is that the hoist did not overwrite it with the root's binding.
        let parsed = parse_packet(&ambiguous).expect("parses on its own declarations");
        let region = parsed
            .iter()
            .find(|p| p.subject.as_deref() == Some("Sam3Region:wolf/01"))
            .expect("region");
        assert!(
            region
                .facts
                .iter()
                .any(|(p, _)| p.starts_with("https://example.com/other/")),
            "the element's own binding wins, never the hoisted one"
        );
    }
}

#[cfg(test)]
mod flat_block_tests {
    use super::*;

    #[test]
    fn pan_block_is_flat_and_every_id_is_in_bracket_form() {
        let p = ImagePacket {
            iri: "https://subtexture.org/pan/Image/abcd2345".into(),
            created_date: "2026-09-05T00:00:09-07:00".into(),
            fields: vec![
                (
                    "mediaPath".into(),
                    FieldValue::Scalar("image/2026/09/05/20260905-000009-abcd2345.png".into()),
                ),
                (
                    "shortCaption".into(),
                    FieldValue::Scalar("A wolf on a ridge at dusk.".into()),
                ),
                (
                    "longCaption".into(),
                    FieldValue::Scalar(
                        "A grey wolf stands on a rocky ridge, lit from the left by a low sun."
                            .into(),
                    ),
                ),
                (
                    "sceneObjects".into(),
                    FieldValue::Bag(vec!["wolf".into(), "rock".into(), "sky".into()]),
                ),
                ("sceneMood".into(), FieldValue::Scalar("still".into())),
            ],
            thumbnail: Some(ThumbRef {
                id: "th2umb02".into(),
                path: "image/img/jpg/2026/09/05/20260905-000009-abcd2345_512.jpg".into(),
                width: 341,
                height: 512,
                produced_date: "2026-09-05T00:00:09-07:00".into(),
            }),
            enrichment: vec![(
                "captionData".into(),
                vec![crate::enrich::EnrichmentRef {
                    id: "enri2345".into(),
                    model: "qwen/qwen3.8-27b".into(),
                    path: "caption/2026/09/05/abcd2345.xml".into(),
                    count: None,
                    produced_date: "2026-09-05T10:02:40-07:00".into(),
                    model_reply_path: None,
                    request: None,
                    revision: None,
                    provider: None,
                    provider_version: None,
                }],
            )],
        };
        let desc = build_pan_description(&p, &crate::Addresses::unscoped());
        assert!(!desc.contains("<pan:image"), "no wrapper struct: {desc}");
        assert!(
            desc.contains("<pan:id>&lt;pan/Image/abcd2345&gt;</pan:id>"),
            "image id in bracket form: {desc}"
        );
        assert!(
            desc.contains("<pan:id>&lt;pan/Enrichment/enri2345&gt;</pan:id>"),
            "enrichment id in bracket form: {desc}"
        );
        assert!(
            desc.contains("<pan:id>&lt;pan/Thumbnail/th2umb02&gt;</pan:id>"),
            "thumbnail id in bracket form inside the struct: {desc}"
        );
        let parsed = parse_packet(&build_packet(&p, &crate::Addresses::unscoped())).unwrap();
        let th = parsed
            .iter()
            .flat_map(|s| s.structs.iter())
            .find(|(pred, _)| pred.ends_with("/thumbnail"))
            .and_then(|(_, members)| members.first())
            .expect("the reader returns the thumbnail struct");
        let id = th
            .iter()
            .find(|(f, _)| f.ends_with("/id"))
            .map(|(_, v)| v.value().to_string());
        assert_eq!(
            id.as_deref(),
            Some("<pan/Thumbnail/th2umb02>"),
            "reader returns the thumbnail id: {th:?}"
        );
        let produced = th
            .iter()
            .find(|(f, _)| f.ends_with("/producedDate"))
            .map(|(_, v)| v.value().to_string());
        assert_eq!(
            produced.as_deref(),
            Some("2026-09-05T00:00:09-07:00"),
            "the thumbnail struct carries pan:producedDate (#27): {th:?}"
        );
        assert!(
            desc.contains("<pan:createdDate>"),
            "creation time under pan:, not git-lex: {desc}"
        );
        assert!(
            desc.contains("<pan:shortCaption>A wolf on a ridge at dusk.</pan:shortCaption>"),
            "{desc}"
        );
        assert!(desc.contains("<pan:longCaption>"), "{desc}");
        assert!(desc.contains("<pan:sceneObjects><rdf:Bag><rdf:li>wolf</rdf:li><rdf:li>rock</rdf:li><rdf:li>sky</rdf:li></rdf:Bag></pan:sceneObjects>"), "scene objects as a bag: {desc}");
        assert!(
            desc.contains("<pan:sceneMood>still</pan:sceneMood>"),
            "{desc}"
        );
        assert!(!desc.contains("dc:"), "no dc:description: {desc}");
        assert!(
            !desc.contains("git-lex"),
            "the file carries only the pan namespace in Pan's block: {desc}"
        );
        assert!(
            !desc.contains("https://subtexture.org/pan/"),
            "no expanded IRI anywhere in the block: {desc}"
        );
        // Flat fields sit directly on the Description.
        assert!(desc.contains(
            "      <pan:mediaPath>image/2026/09/05/20260905-000009-abcd2345.png</pan:mediaPath>"
        ));
        // And the whole thing still parses, with mediaPath on the root subject.
        let packet = compose_packet(None, &desc);
        let parsed = parse_packet(&packet).unwrap();
        let root = parsed.iter().find(|p| p.subject.is_none()).expect("root");
        let mp: Vec<String> = root
            .facts
            .iter()
            .filter(|(p, _)| p == &format!("{PAN_NS}mediaPath"))
            .flat_map(|(_, v)| v.iter().map(|t| t.value().to_string()))
            .collect();
        assert_eq!(mp, vec!["image/2026/09/05/20260905-000009-abcd2345.png"]);
    }

    #[test]
    fn bracket_of_iri_covers_pan_and_other_kit_iris() {
        assert_eq!(
            crate::Addresses::unscoped().bracket("https://subtexture.org/pan/Image/abc"),
            "<pan/Image/abc>"
        );
        assert_eq!(
            crate::Addresses::unscoped().bracket("https://subtexture.org/pan/Enrichment/x1"),
            "<pan/Enrichment/x1>"
        );
        assert_eq!(
            crate::Addresses::unscoped().bracket("https://subtexture.org/copia/Moment/m1"),
            "<copia/Moment/m1>"
        );
        assert_eq!(crate::Addresses::unscoped().bracket("urn:other"), "urn:other");
    }

    /// Dev aid, not a check: with `PAN_SAMPLE_PNG=/path/out.png` set, write a
    /// tiny PNG carrying a full new-shape packet so `exiftool` can be pointed
    /// at the real bytes. Does nothing otherwise.
    #[test]
    fn write_sample_png_when_asked() {
        let Ok(out) = std::env::var("PAN_SAMPLE_PNG") else {
            return;
        };
        let desc = build_pan_description(&ImagePacket {
            iri: "https://subtexture.org/pan/Image/abcd2345".into(),
            created_date: "2026-09-05T00:00:09-07:00".into(),
            fields: vec![
                (
                    "mediaPath".into(),
                    FieldValue::Scalar("image/2026/09/05/20260905-000009-abcd2345.png".into()),
                ),
                ("mediaType".into(), FieldValue::Scalar("image/png".into())),
                ("width".into(), FieldValue::Scalar("1280".into())),
                ("height".into(), FieldValue::Scalar("1920".into())),
                (
                    "shortCaption".into(),
                    FieldValue::Scalar("A sample caption.".into()),
                ),
                (
                    "longCaption".into(),
                    FieldValue::Scalar("A sample caption, at length.".into()),
                ),
                ("sceneObjects".into(), FieldValue::Bag(vec!["wolf".into()])),
            ],
            thumbnail: Some(ThumbRef {
                id: "th3umb03".into(),
                path: "image/img/jpg/2026/09/05/20260905-000009-abcd2345_512.jpg".into(),
                width: 341,
                height: 512,
                produced_date: "2026-09-05T00:00:09-07:00".into(),
            }),
            enrichment: vec![(
                "captionData".into(),
                vec![crate::enrich::EnrichmentRef {
                    id: "enri2345".into(),
                    model: "qwen/qwen3.8-27b".into(),
                    path: "caption/2026/09/05/abcd2345.xml".into(),
                    count: None,
                    produced_date: "2026-09-05T10:02:40-07:00".into(),
                    model_reply_path: None,
                    request: None,
                    revision: None,
                    provider: None,
                    provider_version: None,
                }],
            )],
        }, &crate::Addresses::unscoped());
        let copia = "<rdf:Description rdf:about=\"\" xmlns:copia=\"https://subtexture.org/ontology/copia/\" xmlns:pan=\"https://subtexture.org/ontology/pan/\" xmlns:git-lex=\"https://subtexture.org/ontology/git-lex/\">\n  <copia:momentId>abcd2345efgh-1-4</copia:momentId>\n  <copia:seed>1234567890</copia:seed>\n  <git-lex:createdDate>2026-09-04T21:31:34-07:00</git-lex:createdDate>\n  <pan:relatedToId>&lt;copia/Moment/abcd2345efgh-1-4&gt;</pan:relatedToId>\n</rdf:Description>";
        let arrived = format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n{copia}\n</rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>"
        );
        let packet = compose_packet(Some(&arrived), &desc);
        let png =
            write_packet_into_png_bytes(&super::tests::make_test_png(8, 8, 1), &packet).unwrap();
        std::fs::write(&out, png).unwrap();
    }
}
