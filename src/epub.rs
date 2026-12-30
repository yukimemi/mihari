use std::{
    collections::{HashMap, HashSet},
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use roxmltree::{Document, Node, ParsingOptions};
use zip::{
    CompressionMethod, ZipArchive,
    read::{ArchiveOffset, Config, ZipReadOptions},
    unstable::read::ZipIterable,
};

use crate::album::EXTENSIONS;

const CONTAINER: &str = "META-INF/container.xml";
const ENCRYPTION: &str = "META-INF/encryption.xml";
const OCF: &str = "urn:oasis:names:tc:opendocument:xmlns:container";
const OPF: &str = "http://www.idpf.org/2007/opf";
const XHTML: &str = "http://www.w3.org/1999/xhtml";
const SVG: &str = "http://www.w3.org/2000/svg";
const XLINK: &str = "http://www.w3.org/1999/xlink";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const XMLENC: &str = "http://www.w3.org/2001/04/xmlenc#";
const MAX_ENTRIES: usize = 20_000;
const MAX_ZIP_METADATA: u64 = 16 * 1024 * 1024;
const MAX_PAGES: usize = 10_000;
const MAX_XML: u64 = 2 * 1024 * 1024;
const XML_BUDGET: u64 = 32 * 1024 * 1024;
const MAX_PATH: usize = 4096;

type Element<'a, 'input> = Node<'a, 'input>;

pub(crate) type IndexedArchive<R> = ZipArchive<ArchiveReader<R>>;

pub(crate) struct ArchiveReader<R> {
    inner: R,
    index: Option<IndexLimit>,
}

struct IndexLimit {
    active: Arc<AtomicBool>,
    start: u64,
    position: u64,
    remaining: u64,
}

impl<R> ArchiveReader<R> {
    pub(crate) fn unbounded(inner: R) -> Self {
        Self { inner, index: None }
    }

    fn index_limit(index: &mut Option<IndexLimit>) -> Option<&mut IndexLimit> {
        if index
            .as_ref()
            .is_some_and(|limit| !limit.active.load(Ordering::Relaxed))
        {
            *index = None;
        }
        index.as_mut()
    }
}

fn metadata_limit_error() -> io::Error {
    invalid("EPUB ZIP metadata exceeds the index read limit")
}

impl<R: Read> Read for ArchiveReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(index) = Self::index_limit(&mut self.index) else {
            return self.inner.read(buf);
        };
        if buf.is_empty() {
            return Ok(0);
        }
        if index.position < index.start || index.remaining == 0 {
            return Err(metadata_limit_error());
        }
        let len = buf.len().min(index.remaining as usize);
        let read = self.inner.read(&mut buf[..len])?;
        index.remaining -= read as u64;
        index.position += read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for ArchiveReader<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let position = self.inner.seek(position)?;
        if let Some(index) = Self::index_limit(&mut self.index) {
            index.position = position;
            if position < index.start {
                return Err(metadata_limit_error());
            }
        }
        Ok(position)
    }
}

pub(crate) fn open<R: Read + Seek>(mut reader: R) -> io::Result<(IndexedArchive<R>, Vec<usize>)> {
    let end = reader.seek(SeekFrom::End(0))?;
    let active = Arc::new(AtomicBool::new(true));
    // Restrict both ZIP readers to the metadata tail before either parses an end record.
    let mut reader = ArchiveReader {
        inner: reader,
        index: Some(IndexLimit {
            active: Arc::clone(&active),
            start: end.saturating_sub(MAX_ZIP_METADATA),
            position: end,
            remaining: 2 * MAX_ZIP_METADATA,
        }),
    };
    let config = Config {
        archive_offset: ArchiveOffset::Known(0),
    };
    // Check the entry count from the end record before ZIP builds its index.
    let count = ZipIterable::try_new(&mut reader, config)?.len();
    if count > MAX_ENTRIES {
        return Err(invalid("too many ZIP entries"));
    }
    let mut zip = ZipArchive::with_config(config, reader)?;
    active.store(false, Ordering::Relaxed);
    if zip.has_duplicate_names() || zip.len() != count {
        return Err(invalid(
            "duplicate ZIP names or inconsistent central directory",
        ));
    }
    let pages = Book {
        zip: &mut zip,
        budget: XML_BUDGET,
        obfuscated: HashSet::new(),
    }
    .pages()?;
    Ok((zip, pages))
}

struct Book<'a, R> {
    zip: &'a mut ZipArchive<R>,
    budget: u64,
    obfuscated: HashSet<String>,
}

impl<R: Read + Seek> Book<'_, R> {
    fn pages(mut self) -> io::Result<Vec<usize>> {
        self.check_encryption()?;
        let source = self.read_xml(CONTAINER)?;
        let doc = parse_xml(&source, CONTAINER)?;
        let container = root(&doc, OCF, "container")?;
        let rootfile = children(one(container, OCF, "rootfiles")?, OCF, "rootfile")
            .next()
            .ok_or_else(|| invalid("no EPUB package in container.xml"))?;
        if attr(rootfile, "media-type")? != "application/oebps-package+xml" {
            return Err(invalid("unsupported rootfile media type in container.xml"));
        }
        let package_path = resolve("", attr(rootfile, "full-path")?)?;
        let source = self.read_xml(&package_path)?;
        let doc = parse_xml(&source, &package_path)?;
        let package = root(&doc, OPF, "package")?;
        let mut manifest = HashMap::new();
        for item in children(one(package, OPF, "manifest")?, OPF, "item") {
            let id = attr(item, "id")?;
            if manifest.insert(id, item).is_some() {
                return Err(invalid(format!("duplicate manifest ID {id}")));
            }
        }
        let mut pages = Vec::new();
        let spine = one(package, OPF, "spine")?;
        for itemref in spine.children() {
            if !itemref.has_tag_name((OPF, "itemref")) {
                empty_text(itemref).map_err(|_| invalid("unexpected content in OPF spine"))?;
                continue;
            }
            let id = attr(itemref, "idref")?;
            let item = manifest
                .get(id)
                .ok_or_else(|| invalid(format!("spine item {id} is missing from the manifest")))?;
            self.spine_item(&package_path, *item, &mut pages)
                .map_err(|error| invalid(format!("spine item {id}: {error}")))?;
        }
        if pages.is_empty() {
            return Err(invalid("EPUB spine contains no image pages"));
        }
        Ok(pages)
    }

    fn check_encryption(&mut self) -> io::Result<()> {
        if self
            .zip
            .index_for_name_raw(b"META-INF/rights.xml")
            .is_some()
        {
            return Err(invalid("EPUB DRM is not supported (rights.xml)"));
        }
        if self.zip.index_for_name_raw(ENCRYPTION.as_bytes()).is_none() {
            return Ok(());
        }
        let source = self.read_xml(ENCRYPTION)?;
        let doc = parse_xml(&source, ENCRYPTION)?;
        for encrypted in root(&doc, OCF, "encryption")?
            .children()
            .filter(Node::is_element)
        {
            if !encrypted.has_tag_name((XMLENC, "EncryptedData")) {
                return Err(invalid("unsupported EPUB encryption metadata"));
            }
            let method = one(encrypted, XMLENC, "EncryptionMethod")?;
            if !matches!(
                attr(method, "Algorithm")?,
                "http://www.idpf.org/2008/embedding" | "http://ns.adobe.com/pdf/enc#RC"
            ) {
                return Err(invalid("EPUB encryption or DRM is not supported"));
            }
            let data = one(encrypted, XMLENC, "CipherData")?;
            let reference = one(data, XMLENC, "CipherReference")?;
            self.obfuscated
                .insert(resolve("", attr(reference, "URI")?)?);
        }
        Ok(())
    }

    fn entry(&self, path: &str) -> io::Result<usize> {
        if self.obfuscated.contains(path) {
            return Err(invalid(format!("required resource {path} is obfuscated")));
        }
        let index = self
            .zip
            .index_for_name_raw(path.as_bytes())
            .ok_or_else(|| invalid(format!("missing archive resource {path}")))?;
        let entry = self.zip.by_index_data(index)?;
        if !entry.is_file() || entry.is_symlink() || entry.name()? != path {
            return Err(invalid(format!("invalid archive resource {path}")));
        }
        if entry.encrypted() {
            return Err(invalid(format!("ZIP encryption is not supported: {path}")));
        }
        if !matches!(
            entry.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            return Err(invalid(format!("unsupported ZIP compression: {path}")));
        }
        Ok(index)
    }

    fn read_xml(&mut self, path: &str) -> io::Result<String> {
        let index = self.entry(path)?;
        let entry = self
            .zip
            .by_index_with_options(
                index,
                ZipReadOptions::new().enforce_header_consistency(true),
            )
            .map_err(|e| invalid(format!("{path}: {e}")))?;
        let cost = entry.size().max(entry.compressed_size());
        let limit = MAX_XML.min(self.budget);
        if cost > limit {
            return Err(invalid(format!("EPUB XML read limit exceeded at {path}")));
        }
        let mut text = String::new();
        entry
            .take(limit + 1)
            .read_to_string(&mut text)
            .map_err(|e| invalid(format!("reading {path}: {e}")))?;
        let cost = cost.max(text.len() as u64);
        if cost > limit {
            return Err(invalid(format!("EPUB XML read limit exceeded at {path}")));
        }
        self.budget -= cost;
        Ok(text)
    }

    fn spine_item(
        &mut self,
        package: &str,
        item: Element<'_, '_>,
        pages: &mut Vec<usize>,
    ) -> io::Result<()> {
        let path = resolve(package, attr(item, "href")?)?;
        match attr(item, "media-type")? {
            "application/xhtml+xml" => {
                let mut source = self.read_xml(&path)?;
                strip_html_doctype(&mut source);
                let doc = parse_xml(&source, &path)?;
                let count = pages.len();
                xhtml_resources(&doc, |resource| match resource {
                    XhtmlResource::Image(href) => self.push_image(&resolve(&path, href)?, pages),
                    XhtmlResource::Stylesheet(href) => {
                        let css_path = resolve(&path, href)?;
                        if !layout_reset_css(&self.read_xml(&css_path)?) {
                            return Err(invalid(format!("unsupported stylesheet: {css_path}")));
                        }
                        Ok(())
                    }
                })
                .map_err(|e| invalid(format!("{path}: {e}")))?;
                if pages.len() == count {
                    return Err(invalid(format!("no images in {path}")));
                }
                Ok(())
            }
            "image/svg+xml" => {
                let source = self.read_xml(&path)?;
                let doc = parse_xml(&source, &path)?;
                let href = svg_image(root(&doc, SVG, "svg")?)
                    .map_err(|e| invalid(format!("{path}: {e}")))?;
                self.push_image(&resolve(&path, href)?, pages)
            }
            media_type if raster_media_type(media_type) => self.push_image(&path, pages),
            media_type => Err(invalid(format!(
                "unsupported media type {media_type} in {path}"
            ))),
        }
    }

    fn push_image(&self, path: &str, pages: &mut Vec<usize>) -> io::Result<()> {
        if pages.len() == MAX_PAGES {
            return Err(invalid("too many EPUB image pages"));
        }
        if !Path::new(path)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                EXTENSIONS
                    .iter()
                    .any(|supported| ext.eq_ignore_ascii_case(supported))
            })
        {
            return Err(invalid(format!("unsupported raster image path {path}")));
        }
        pages.push(self.entry(path)?);
        Ok(())
    }
}

fn raster_media_type(mime: &str) -> bool {
    matches!(
        mime,
        "image/jpeg"
            | "image/png"
            | "image/gif"
            | "image/webp"
            | "image/jxl"
            | "image/heic"
            | "image/heif"
            | "image/bmp"
            | "image/x-ms-bmp"
            | "image/tiff"
            | "image/vnd.microsoft.icon"
            | "image/x-icon"
            | "image/x-portable-anymap"
            | "image/x-portable-bitmap"
            | "image/x-portable-graymap"
            | "image/x-portable-pixmap"
            | "image/x-portable-arbitrarymap"
    )
}

fn strip_html_doctype(source: &mut String) {
    // Accept the inert HTML5 declaration without enabling XML DTD processing.
    const HTML_DOCTYPE: &str = "<!DOCTYPE html>";
    let mut rest = source.trim_start_matches('\u{feff}');
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\n', '\r']);
        let end = if rest.starts_with("<!--") {
            "-->"
        } else if rest.starts_with("<?") {
            "?>"
        } else {
            break;
        };
        let Some((_, tail)) = rest.split_once(end) else {
            return;
        };
        rest = tail;
    }
    if rest.starts_with(HTML_DOCTYPE) {
        let start = source.len() - rest.len();
        source.replace_range(start..start + HTML_DOCTYPE.len(), "");
    }
}

fn parse_xml<'a>(source: &'a str, path: &str) -> io::Result<Document<'a>> {
    let doc = Document::parse_with_options(
        source,
        ParsingOptions {
            nodes_limit: 100_000,
            ..ParsingOptions::default()
        },
    )
    .map_err(|e| invalid(format!("invalid XML in {path}: {e}")))?;
    if doc.descendants().any(|node| {
        node.attribute((XML, "base")).is_some()
            || node.pi().is_some_and(|pi| pi.target == "xml-stylesheet")
    }) {
        return Err(invalid(format!(
            "xml:base and xml-stylesheet are unsupported in {path}"
        )));
    }
    Ok(doc)
}

fn root<'a, 'input>(
    doc: &'a Document<'input>,
    ns: &str,
    name: &str,
) -> io::Result<Element<'a, 'input>> {
    let root = doc.root_element();
    if !root.has_tag_name((ns, name)) {
        return Err(invalid(format!("expected {name} in namespace {ns}")));
    }
    Ok(root)
}

fn children<'a, 'input, 'b>(
    node: Element<'a, 'input>,
    ns: &'b str,
    name: &'b str,
) -> impl Iterator<Item = Element<'a, 'input>> + use<'a, 'input, 'b> {
    node.children()
        .filter(move |child| child.has_tag_name((ns, name)))
}

fn one<'a, 'input>(
    node: Element<'a, 'input>,
    ns: &str,
    name: &str,
) -> io::Result<Element<'a, 'input>> {
    let mut children = children(node, ns, name);
    let child = children
        .next()
        .ok_or_else(|| invalid(format!("missing {name} element")))?;
    if children.next().is_some() {
        return Err(invalid(format!("duplicate {name} element")));
    }
    Ok(child)
}

fn attr<'a>(node: Element<'a, '_>, name: &str) -> io::Result<&'a str> {
    node.attribute(name)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid(format!("missing {name} on {}", node.tag_name().name())))
}

enum XhtmlResource<'a> {
    Image(&'a str),
    Stylesheet(&'a str),
}

fn xhtml_resources(
    doc: &Document<'_>,
    mut resource: impl FnMut(XhtmlResource<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let html = root(doc, XHTML, "html")?;
    html_attributes(html)?;
    let body = one(html, XHTML, "body")?;
    let mut head_seen = false;
    for child in html.children() {
        if child == body {
            continue;
        }
        if child.has_tag_name((XHTML, "head")) && !head_seen {
            head_seen = true;
            html_attributes(child)?;
            for metadata in child.children() {
                match (metadata.tag_name().namespace(), metadata.tag_name().name()) {
                    (Some(XHTML), "title")
                        if !metadata.children().any(|node| node.is_element()) =>
                    {
                        html_attributes(metadata)?;
                    }
                    (Some(XHTML), "meta")
                        if !metadata.has_children()
                            && metadata.attribute("http-equiv").is_none() =>
                    {
                        html_attributes(metadata)?;
                    }
                    (Some(XHTML), "link")
                        if !metadata.has_children()
                            && metadata.attribute("rel").is_some_and(stylesheet_rel) =>
                    {
                        html_attributes(metadata)?;
                        resource(XhtmlResource::Stylesheet(attr(metadata, "href")?))?;
                    }
                    _ => empty_text(metadata)?,
                }
            }
        } else {
            empty_text(child)?;
        }
    }
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        let name = node.tag_name().name();
        match (node.tag_name().namespace(), name) {
            (Some(XHTML), "img") => {
                html_attributes(node)?;
                if node.has_children() || node.attribute("srcset").is_some() {
                    return Err(invalid("unsupported XHTML img content"));
                }
                resource(XhtmlResource::Image(attr(node, "src")?))?;
            }
            (Some(SVG), "svg") => resource(XhtmlResource::Image(svg_image(node)?))?,
            (
                Some(XHTML),
                "body" | "div" | "p" | "span" | "main" | "section" | "article" | "figure" | "br",
            ) => {
                html_attributes(node)?;
                if name == "br" && node.has_children() {
                    return Err(invalid("unexpected XHTML br content"));
                }
                pending.extend(node.children().rev());
            }
            _ => empty_text(node)?,
        }
    }
    Ok(())
}

// Accept only the zero-valued layout resets used by simple fixed-layout wrappers.
fn layout_reset_css(css: &str) -> bool {
    let mut css = css.trim_start_matches('\u{feff}').trim_ascii();
    if let Some(rest) = css.strip_prefix(r#"@charset "UTF-8";"#) {
        css = rest.trim_ascii();
    }
    while !css.is_empty() {
        let Some((rule, rest)) = css.split_once('}') else {
            return false;
        };
        let Some((selectors, declarations)) = rule.split_once('{') else {
            return false;
        };
        if !selectors
            .split(',')
            .all(|selector| matches!(selector.trim_ascii(), "html" | "body" | "svg"))
            || !declarations.split(';').all(|declaration| {
                let declaration = declaration.trim_ascii();
                declaration.is_empty()
                    || declaration.split_once(':').is_some_and(|(name, value)| {
                        matches!(name.trim_ascii(), "margin" | "padding" | "font-size")
                            && value.trim_ascii() == "0"
                    })
            })
        {
            return false;
        }
        css = rest.trim_ascii();
    }
    true
}

fn stylesheet_rel(rel: &str) -> bool {
    let mut stylesheet = false;
    for token in rel.split_ascii_whitespace() {
        if token.eq_ignore_ascii_case("stylesheet") {
            stylesheet = true;
        } else if !token.eq_ignore_ascii_case("alternate") {
            return false;
        }
    }
    stylesheet
}

fn html_attributes(node: Element<'_, '_>) -> io::Result<()> {
    if node.attributes().any(|attr| {
        attr.namespace().is_none()
            && (matches!(attr.name(), "style" | "hidden" | "background")
                || attr.name().starts_with("on"))
    }) {
        return Err(invalid(
            "XHTML styling, hidden content and scripts are not supported",
        ));
    }
    Ok(())
}

fn svg_image<'a>(svg: Element<'a, '_>) -> io::Result<&'a str> {
    let picture = one(svg, SVG, "image")?;
    for child in svg.children().filter(|node| *node != picture) {
        if child.has_tag_name((SVG, "title")) || child.has_tag_name((SVG, "desc")) {
            if child.children().any(|node| node.is_element()) {
                return Err(invalid("unsupported SVG metadata"));
            }
        } else if !svg_link_hotspot(child) {
            empty_text(child)?;
        }
    }
    if svg.attributes().any(|attr| {
        attr.namespace().is_some()
            || !matches!(
                attr.name(),
                "width" | "height" | "viewBox" | "preserveAspectRatio" | "version" | "id" | "class"
            )
    }) || picture.attributes().any(|attr| match attr.namespace() {
        None => !matches!(
            attr.name(),
            "href" | "x" | "y" | "width" | "height" | "preserveAspectRatio" | "id" | "class"
        ),
        Some(XLINK) => attr.name() != "href",
        _ => true,
    }) {
        return Err(invalid("SVG styling and composition are not supported"));
    }
    if !svg_shows_whole_image(svg, picture) {
        return Err(invalid("SVG cropping or unsupported viewport geometry"));
    }
    for child in picture.children() {
        empty_text(child)?;
    }
    match (
        picture.attribute("href"),
        picture.attribute((XLINK, "href")),
    ) {
        (Some(href), None) | (None, Some(href)) => Ok(href),
        (Some(href), Some(legacy)) if href == legacy => Ok(href),
        _ => Err(invalid("expected one unambiguous SVG image href")),
    }
}

// Fixed-layout tables of contents use transparent hit areas over the raster.
fn svg_link_hotspot(node: Element<'_, '_>) -> bool {
    node.has_tag_name((SVG, "a"))
        && node.attributes().all(|attr| match attr.namespace() {
            None => matches!(attr.name(), "href" | "target"),
            Some(XLINK) => attr.name() == "href",
            _ => false,
        })
        && node.children().all(|rect| {
            if !rect.is_element() {
                return empty_text(rect).is_ok();
            }
            rect.has_tag_name((SVG, "rect"))
                && rect.attribute("fill-opacity").is_some_and(svg_decimal_zero)
                && rect.attributes().all(|attr| {
                    attr.namespace().is_none()
                        && matches!(attr.name(), "x" | "y" | "width" | "height" | "fill-opacity")
                })
                && rect.children().all(|child| empty_text(child).is_ok())
        })
}

fn svg_decimal_zero(value: &str) -> bool {
    let value = value.trim_ascii();
    let value = value.strip_prefix(['+', '-']).unwrap_or(value);
    let zeros = |digits: &str| digits.bytes().all(|digit| digit == b'0');
    // A decimal point must be followed by digits in a CSS number.
    match value.split_once('.') {
        Some((whole, fraction)) => zeros(whole) && !fraction.is_empty() && zeros(fraction),
        None => !value.is_empty() && zeros(value),
    }
}

fn svg_shows_whole_image(svg: Element<'_, '_>, picture: Element<'_, '_>) -> bool {
    if ["x", "y"].into_iter().any(|name| {
        picture.attribute(name).is_some_and(|value| {
            !matches!(
                svg_length(value),
                Some(Length::Units(0.0) | Length::Percent(0.0))
            )
        })
    }) || [svg, picture].into_iter().any(|node| {
        node.attribute("preserveAspectRatio").is_some_and(|value| {
            let mut parts = value.split_ascii_whitespace();
            match parts.next() {
                Some("none") => parts.next().is_some(),
                Some(
                    "xMinYMin" | "xMidYMin" | "xMaxYMin" | "xMinYMid" | "xMidYMid" | "xMaxYMid"
                    | "xMinYMax" | "xMidYMax" | "xMaxYMax",
                ) => !matches!(parts.next(), None | Some("meet")) || parts.next().is_some(),
                _ => true,
            }
        })
    }) {
        return false;
    }

    let view_box = if let Some(value) = svg.attribute("viewBox") {
        if value.split(',').any(|part| part.trim().is_empty()) {
            return false;
        }
        let mut numbers = value
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|part| !part.is_empty())
            .map(str::parse::<f64>);
        let (Some(Ok(0.0)), Some(Ok(0.0)), Some(Ok(w)), Some(Ok(h)), None) = (
            numbers.next(),
            numbers.next(),
            numbers.next(),
            numbers.next(),
            numbers.next(),
        ) else {
            return false;
        };
        if !positive_finite(w) || !positive_finite(h) {
            return false;
        }
        [Some(w), Some(h)]
    } else {
        [None, None]
    };

    let axes = ["width", "height"];
    // A bare wrapper is a reference to the original image. Otherwise, both
    // image dimensions must fit in the viewBox (or viewport).
    if view_box[0].is_none()
        && axes
            .into_iter()
            .all(|axis| svg.attribute(axis).is_none() && picture.attribute(axis).is_none())
    {
        return true;
    }
    axes.into_iter().zip(view_box).all(|(axis, view_extent)| {
        let viewport = svg.attribute(axis);
        let image = picture.attribute(axis);
        let viewport_length = viewport.and_then(svg_length);
        if viewport.is_some() && !viewport_length.is_some_and(Length::positive) {
            return false;
        }
        match image.and_then(svg_length) {
            Some(Length::Percent(size)) => positive_finite(size) && size <= 100.0,
            Some(Length::Units(size)) => {
                let available = view_extent.or(match viewport_length {
                    Some(Length::Units(extent)) => Some(extent),
                    _ => None,
                });
                positive_finite(size) && available.is_some_and(|extent| size <= extent)
            }
            None => false,
        }
    })
}

#[derive(Clone, Copy)]
enum Length {
    Units(f64),
    Percent(f64),
}

impl Length {
    fn positive(self) -> bool {
        match self {
            Self::Units(size) | Self::Percent(size) => positive_finite(size),
        }
    }
}

fn positive_finite(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn svg_length(value: &str) -> Option<Length> {
    let value = value.trim();
    if let Some(percent) = value.strip_suffix('%') {
        percent.parse().ok().map(Length::Percent)
    } else {
        value
            .strip_suffix("px")
            .unwrap_or(value)
            .parse()
            .ok()
            .map(Length::Units)
    }
}

fn empty_text(node: Element<'_, '_>) -> io::Result<()> {
    if node.is_element() {
        return Err(invalid(format!(
            "unsupported markup: {}",
            node.tag_name().name()
        )));
    }
    if node.is_text()
        && !node
            .text()
            .unwrap()
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Err(invalid("reflowable text is not supported"));
    }
    Ok(())
}

fn resolve(document: &str, href: &str) -> io::Result<String> {
    let bad = || invalid(format!("invalid local EPUB reference {href:?}"));
    if href.len() > MAX_PATH || href.contains(['?', '#']) {
        return Err(bad());
    }
    let mut path = document
        .rsplit_once('/')
        .map_or(String::new(), |(parent, _)| parent.to_owned());
    let mut segments = href.split('/').peekable();
    while let Some(segment) = segments.next() {
        let mut decoded = Vec::with_capacity(segment.len());
        let mut bytes = segment.bytes();
        while let Some(byte) = bytes.next() {
            let byte = if byte == b'%' {
                let mut hex = || bytes.next().and_then(|b| (b as char).to_digit(16));
                (hex().ok_or_else(bad)? * 16 + hex().ok_or_else(bad)?) as u8
            } else {
                byte
            };
            if matches!(byte, b'/' | b'\\' | b':') || byte.is_ascii_control() {
                return Err(bad());
            }
            decoded.push(byte);
        }
        match std::str::from_utf8(&decoded).map_err(|_| bad())? {
            "" => return Err(bad()),
            "." if segments.peek().is_some() => {}
            ".." if segments.peek().is_some() && !path.is_empty() => {
                path.truncate(path.rfind('/').unwrap_or(0));
            }
            "." | ".." => return Err(bad()),
            name => {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(name);
            }
        }
    }
    if path.len() > MAX_PATH {
        return Err(bad());
    }
    Ok(path)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{Cursor, Write},
    };

    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;
    use crate::{
        album::{Album, ArchiveDirection},
        loader::decode_original,
    };

    const CONTAINER_XML: &str = r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
        <rootfiles><rootfile full-path="OPS/Book%20One.opf" media-type="application/oebps-package+xml"/></rootfiles>
    </container>"#;
    const PACKAGE: &str = "OPS/Book One.opf";
    const WRAPPER: &str = "OPS/pages/wrapper.xhtml";
    const ITEM: &str =
        r#"<item id="wrapper" href="pages/wrapper.xhtml" media-type="application/xhtml+xml"/>"#;
    const REF: &str = r#"<itemref idref="wrapper"/>"#;
    const RED: &[u8] = b"P6\n1 1\n255\n\xff\x00\x00";
    const BLUE: &[u8] = b"P6\n1 1\n255\n\x00\x00\xff";

    fn package(items: &str, spine: &str) -> String {
        format!(
            r#"<package xmlns="{OPF}"><manifest>{items}</manifest><spine>{spine}</spine></package>"#
        )
    }

    fn xhtml(body: &str) -> String {
        format!(
            r#"<html xmlns="{XHTML}"><head><title>Fixture</title><meta charset="utf-8"/></head><body>{body}</body></html>"#
        )
    }

    fn fixture(package: &str, entries: &[(&str, &[u8])]) -> anyhow::Result<Vec<u8>> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let deflate = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer.start_file(
            "mimetype",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )?;
        writer.write_all(b"application/epub+zip")?;
        for (name, content) in entries.iter().copied().chain([
            (CONTAINER, CONTAINER_XML.as_bytes()),
            (PACKAGE, package.as_bytes()),
        ]) {
            writer.start_file(name, deflate)?;
            writer.write_all(content)?;
        }
        Ok(writer.finish()?.into_inner())
    }

    fn reject(bytes: Vec<u8>, expected: &str) {
        let Err(error) = open(Cursor::new(bytes)) else {
            panic!("expected EPUB to fail to open: {expected}");
        };
        assert!(error.to_string().contains(expected), "{error}");
    }

    #[test]
    fn epub_spine_order_loader_navigation_and_read_only_album() -> anyhow::Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("book.EPUB");
        let blue = "OPS/images/a.ppm";
        let red = "OPS/images/z &% red.ppm";
        let broken = "OPS/images/broken.ppm";
        let wrapper = format!(
            r#"<?xml version='1.0'?><!-- fixture --><!DOCTYPE html>
        <html xmlns="{XHTML}">
            <head>
                <link rel="stylesheet" type="text/css" href="../style/fixed-layout.css"/>
                <link rel="alternate stylesheet" title="Large" href="../style/large.css"/>
                <link rel="StyleSheet Alternate" title="Small" href="../style/small.css"/>
            </head>
            <body><div>
                <img src="../images/z%20&amp;%25%20red.ppm"/>
                <svg xmlns="{SVG}" xmlns:xlink="{XLINK}" viewBox="0 0 1 1">
                    <image width="1" height="1" xlink:href="../images/a.ppm"/>
                    <a xlink:href="other.xhtml" target="_top">
                        <rect fill-opacity=" 0.0 " x="0" y="0" width="1" height="1"/>
                    </a>
                </svg>
            </div></body>
        </html>"#
        );
        let items = format!(
            r#"{ITEM}
            <item id="blue" href="images/a.ppm" media-type="image/x-portable-pixmap"/>
            <item id="broken" href="images/broken.ppm" media-type="image/x-portable-pixmap"/>"#
        );
        let opf = package(
            &items,
            &format!(r#"{REF}<itemref idref="blue" linear="no"/><itemref idref="broken"/>"#),
        );
        let encryption = format!(
            r#"<encryption xmlns="{OCF}" xmlns:e="{XMLENC}"><e:EncryptedData>
            <e:EncryptionMethod Algorithm="http://www.idpf.org/2008/embedding"/>
            <e:CipherData><e:CipherReference URI="OPS/fonts/unused.otf"/></e:CipherData>
        </e:EncryptedData></encryption>"#
        );
        fs::write(
            &path,
            fixture(
                &opf,
                &[
                    (blue, BLUE),
                    (broken, b"not an image"),
                    (red, RED),
                    (WRAPPER, wrapper.as_bytes()),
                    (
                        "OPS/style/fixed-layout.css",
                        br#"@charset "UTF-8"; html, body { margin: 0; padding: 0; font-size: 0; } svg { padding: 0; }"#,
                    ),
                    ("OPS/style/large.css", b""),
                    ("OPS/style/small.css", b""),
                    (ENCRYPTION, encryption.as_bytes()),
                    ("OPS/fonts/unused.otf", b"obfuscated font"),
                ],
            )?,
        )?;
        fs::write(folder.path().join("book2.cbz"), b"unrelated archive")?;
        fs::write(folder.path().join("local.ppm"), RED)?;

        let mut album = Album::open(&path, true)?;
        assert_eq!(
            album
                .pages()
                .iter()
                .map(|p| (p.id, p.path.as_path()))
                .collect::<Vec<_>>(),
            [
                (0, Path::new(red)),
                (1, Path::new(blue)),
                (2, Path::new(blue)),
                (3, Path::new(broken)),
            ]
        );
        for (page, rgb) in album.pages()[..3]
            .iter()
            .zip([[255, 0, 0], [0, 0, 255], [0, 0, 255]])
        {
            let image = decode_original(album.source(page), false)?;
            assert_eq!(image.get_pixel(0, 0).0, [rgb[0], rgb[1], rgb[2], 255]);
        }
        assert!(decode_original(album.source(&album.pages()[3]), false).is_err());
        assert_eq!(album.visible(true, false), 0..2);
        assert!(album.step_display(true, false, true, false));
        assert_eq!(album.visible(true, false), 2..4);
        assert!(!album.step_display(true, false, true, false));
        assert!(album.adjacent_archive(ArchiveDirection::Next)?.is_none());

        let destination = folder.path().join("sorted");
        let error = album.move_active(&destination).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "EPUB books are read-only");
        assert_eq!(
            album
                .move_selected(&HashSet::from([1, 2]), &destination)
                .error
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            album.undo_batch().error.unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!destination.exists());

        let mut local = Album::open(folder.path(), true)?;
        assert_eq!(local.pages().len(), 1);
        local.move_active(&destination)?;
        assert!(destination.join("local.ppm").is_file());
        assert!(local.undo_batch().error.is_none());
        assert!(folder.path().join("local.ppm").is_file());
        Ok(())
    }

    #[test]
    fn epub_standalone_svg_is_a_single_raster_page() -> anyhow::Result<()> {
        let item = r#"<item id="svg" href="pages/cover.svg" media-type="image/svg+xml"/>"#;
        let opf = package(item, r#"<itemref idref="svg"/>"#);
        let path = "OPS/pages/cover.svg";
        let raster = "OPS/images/front cover.ppm";
        let svg =
            format!(r#"<svg xmlns="{SVG}"><image href="../images/front%20cover.ppm"/></svg>"#);
        let bytes = fixture(&opf, &[(path, svg.as_bytes()), (raster, RED)])?;
        let (zip, pages) = open(Cursor::new(bytes))?;
        assert_eq!(pages, [zip.index_for_name_raw(raster.as_bytes()).unwrap()]);

        for (body, expected) in [
            ("<rect/>", "missing image"),
            (
                "<image href='a.ppm'/><image href='b.ppm'/>",
                "duplicate image",
            ),
            ("<image href='cover.svg'/>", "unsupported raster"),
            ("<image href='missing.ppm'/>", "missing archive resource"),
            (
                "<image href='page.ppm'/><a href='other.xhtml'><rect fill-opacity='0.5'/></a>",
                "unsupported markup: a",
            ),
            (
                "<image href='page.ppm'/><a href='other.xhtml'><rect fill-opacity='0.'/></a>",
                "unsupported markup: a",
            ),
            (
                "<image href='page.ppm'/><a href='other.xhtml'><rect fill-opacity='0' stroke='red'/></a>",
                "unsupported markup: a",
            ),
            (
                "<image href='page.ppm'/><a href='other.xhtml'><text>Chapter</text></a>",
                "unsupported markup: a",
            ),
        ] {
            let svg = format!(r#"<svg xmlns="{SVG}">{body}</svg>"#);
            reject(fixture(&opf, &[(path, svg.as_bytes())])?, expected);
        }
        Ok(())
    }

    #[test]
    fn epub_rejects_svg_crops_of_the_same_raster() -> anyhow::Result<()> {
        let opf = package(ITEM, REF);
        let path = "OPS/pages/two-pages.ppm";
        let mut pixels = b"P6\n200 100\n255\n".to_vec();
        let row = [[255, 0, 0]; 100]
            .into_iter()
            .chain([[0, 0, 255]; 100])
            .flatten()
            .collect::<Vec<_>>();
        for _ in 0..100 {
            pixels.extend_from_slice(&row);
        }
        for (viewport, image) in [
            (
                r#"width="100" height="100" viewBox="0 0 100 100""#,
                r#"width="200" height="100""#,
            ),
            (
                r#"width="100" height="100" viewBox="100 0 100 100""#,
                r#"width="200" height="100""#,
            ),
            (r#"width="100" height="100""#, r#"width="200" height="100""#),
            (
                r#"viewBox="0 0 200 100""#,
                r#"x="-100" width="200" height="100""#,
            ),
            (
                r#"viewBox="0 0 200 100""#,
                r#"width="100" height="100" preserveAspectRatio="xMidYMid slice""#,
            ),
            (
                r#"width="100" height="100" viewBox="0 0 200 100" preserveAspectRatio="xMidYMid slice""#,
                r#"width="100%" height="100%""#,
            ),
            (r#"viewBox="0 0 100 100""#, ""),
        ] {
            let wrapper = xhtml(&format!(
                r#"<svg xmlns="{SVG}" {viewport}><image href="two-pages.ppm" {image}/></svg>"#
            ));
            reject(
                fixture(&opf, &[(WRAPPER, wrapper.as_bytes()), (path, &pixels)])?,
                "SVG cropping or unsupported viewport geometry",
            );
        }

        let wrapper = xhtml(&format!(
            r#"<svg xmlns="{SVG}" width="100%" height="100%" viewBox="0, 0, 200, 100" preserveAspectRatio="xMidYMid meet">
                <image href="two-pages.ppm" width="200px" height="100%"/>
            </svg>"#
        ));
        let (zip, pages) = open(Cursor::new(fixture(
            &opf,
            &[(WRAPPER, wrapper.as_bytes()), (path, &pixels)],
        )?))?;
        assert_eq!(pages, [zip.index_for_name_raw(path.as_bytes()).unwrap()]);
        Ok(())
    }

    #[test]
    fn epub_rejects_unsupported_spine_instead_of_showing_a_partial_book() -> anyhow::Result<()> {
        let direct = r#"<item id="first" href="first.ppm" media-type="image/x-portable-pixmap"/>"#;
        let opf = package(
            &format!("{direct}{ITEM}"),
            &format!(r#"<itemref idref="first"/>{REF}"#),
        );
        for (wrapper, expected) in [
            (
                xhtml(r#"<img src="../first.ppm"/><p>Readable text</p>"#),
                "reflowable text",
            ),
            (xhtml(r#"<img src="../first.ppm"/><script/>"#), "script"),
            (
                xhtml(r#"<img src="../first.ppm"/><link rel="stylesheet" href="layout.css"/>"#),
                "unsupported markup: link",
            ),
            (
                xhtml(r#"<div style="background: url(other.png)"><img src="../first.ppm"/></div>"#),
                "styling",
            ),
            (
                xhtml(&format!(
                    r#"<svg xmlns="{SVG}"><image href="../first.ppm"/><image href="../first.ppm"/></svg>"#
                )),
                "duplicate image",
            ),
            (
                xhtml(r#"<img src="https://example.com/first.ppm"/>"#),
                "invalid local",
            ),
            (
                xhtml(r#"<img src="../FIRST.ppm"/>"#),
                "missing archive resource",
            ),
            (xhtml(r#"<img src="../vector.svg"/>"#), "unsupported raster"),
            (xhtml("<img>"), "invalid XML"),
            (
                format!("<!DOCTYPE html SYSTEM 'local.dtd'>{}", xhtml("")),
                "invalid XML",
            ),
            (
                r#"<html><body><img src="../first.ppm"/></body></html>"#.to_owned(),
                "namespace",
            ),
            (xhtml(""), "no images"),
        ] {
            reject(
                fixture(
                    &opf,
                    &[("OPS/first.ppm", RED), (WRAPPER, wrapper.as_bytes())],
                )?,
                expected,
            );
        }
        reject(
            fixture(&package(ITEM, r#"<itemref idref="absent"/>"#), &[])?,
            "missing from the manifest",
        );
        reject(
            fixture(&package(ITEM, REF), &[])?,
            "missing archive resource",
        );
        reject(fixture(&package(ITEM, ""), &[])?, "no image pages");
        reject(b"not a ZIP".to_vec(), "invalid Zip archive");
        Ok(())
    }

    #[test]
    fn epub_rejects_head_markup_that_can_change_content() -> anyhow::Result<()> {
        let opf = package(ITEM, REF);
        for (markup, expected) in [
            (r#"<base href="../images/"/>"#, "unsupported markup: base"),
            (
                r#"<script src="../replace.js"/>"#,
                "unsupported markup: script",
            ),
            (
                r#"<link rel="preload stylesheet" href="../layout.css"/>"#,
                "unsupported markup: link",
            ),
            (
                r#"<link rel="stylesheet" href="../layout.css" onload="run()"/>"#,
                "scripts are not supported",
            ),
            (
                r#"<style>img { display: none }</style>"#,
                "unsupported markup: style",
            ),
            (
                r#"<meta http-equiv="refresh" content="0; url=other.xhtml"/>"#,
                "unsupported markup: meta",
            ),
        ] {
            let wrapper = format!(
                r#"<html xmlns="{XHTML}"><head>{markup}</head><body><img src="page.ppm"/></body></html>"#
            );
            reject(
                fixture(
                    &opf,
                    &[
                        (WRAPPER, wrapper.as_bytes()),
                        ("OPS/pages/page.ppm", BLUE),
                        ("OPS/images/page.ppm", RED),
                    ],
                )?,
                expected,
            );
        }
        Ok(())
    }

    #[test]
    fn epub_rejects_css_that_changes_page_content() -> anyhow::Result<()> {
        let wrapper = format!(
            r#"<html xmlns="{XHTML}">
                <head><link rel="stylesheet" href="layout.css"/></head>
                <body><svg xmlns="{SVG}">
                    <image href="page.ppm"/>
                    <a href="other.xhtml"><rect width="100" height="100" fill-opacity="0"/></a>
                </svg></body>
            </html>"#
        );
        for css in [
            "svg a rect { fill-opacity: 1; }",
            "svg { overflow: hidden; }",
            "@import 'other.css';",
            "body { margin: 0",
        ] {
            reject(
                fixture(
                    &package(ITEM, REF),
                    &[
                        (WRAPPER, wrapper.as_bytes()),
                        ("OPS/pages/page.ppm", BLUE),
                        ("OPS/pages/layout.css", css.as_bytes()),
                    ],
                )?,
                "unsupported stylesheet",
            );
        }
        Ok(())
    }

    #[test]
    fn epub_rejects_large_zip_index_with_few_entries() -> anyhow::Result<()> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let suffix = "x".repeat(60_000);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..=(MAX_ZIP_METADATA / suffix.len() as u64) {
            writer.start_file(format!("{i}{suffix}"), options)?;
        }
        reject(writer.finish()?.into_inner(), "ZIP metadata exceeds");
        Ok(())
    }

    #[test]
    fn epub_reads_pages_outside_the_zip_metadata_window() -> anyhow::Result<()> {
        let wrapper = xhtml(r#"<img src="../page.ppm"/>"#);
        let bytes = fixture(
            &package(ITEM, REF),
            &[(WRAPPER, wrapper.as_bytes()), ("OPS/page.ppm", RED)],
        )?;
        let mut writer = ZipWriter::new_append(Cursor::new(bytes))?;
        writer.start_file(
            "unused.bin",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )?;
        io::copy(&mut io::repeat(0).take(MAX_ZIP_METADATA), &mut writer)?;
        let (mut zip, pages) = open(writer.finish()?)?;
        assert_eq!(pages.len(), 1);
        let mut image = Vec::new();
        zip.by_index(pages[0])?.read_to_end(&mut image)?;
        assert_eq!(image, RED);
        Ok(())
    }

    #[test]
    fn epub_rejects_drm_or_ambiguous_archive_names() -> anyhow::Result<()> {
        let opf = package(ITEM, REF);
        let wrapper = xhtml(r#"<img src="../page.ppm"/>"#);
        let entries = [(WRAPPER, wrapper.as_bytes()), ("OPS/page.ppm", BLUE)];
        for (algo, expected) in [
            (
                "http://www.idpf.org/2008/embedding",
                "required resource OPS/page.ppm is obfuscated",
            ),
            (
                "http://www.w3.org/2001/04/xmlenc#aes256-cbc",
                "DRM is not supported",
            ),
        ] {
            let encryption = format!(
                r#"<encryption xmlns="{OCF}" xmlns:e="{XMLENC}"><e:EncryptedData>
                <e:EncryptionMethod Algorithm="{algo}"/>
                <e:CipherData><e:CipherReference URI="OPS/page.ppm"/></e:CipherData>
            </e:EncryptedData></encryption>"#
            );
            reject(
                fixture(
                    &opf,
                    &[entries[0], entries[1], (ENCRYPTION, encryption.as_bytes())],
                )?,
                expected,
            );
        }
        let mut duplicate = fixture(&opf, &[entries[0], entries[1], ("OPS/fake.ppm", RED)])?;
        for index in 0..=duplicate.len() - b"OPS/fake.ppm".len() {
            if duplicate[index..].starts_with(b"OPS/fake.ppm") {
                duplicate[index..index + b"OPS/fake.ppm".len()].copy_from_slice(b"OPS/page.ppm");
            }
        }
        reject(duplicate, "duplicate ZIP names");
        Ok(())
    }

    #[test]
    fn epub_rejects_entry_page_and_xml_budget_overruns() -> anyhow::Result<()> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for i in 0..=MAX_ENTRIES {
            writer.start_file(
                format!("{i}"),
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )?;
        }
        reject(writer.finish()?.into_inner(), "too many ZIP entries");

        let image = r#"<item id="raster" href="page.ppm" media-type="image/x-portable-pixmap"/>"#;
        let spine = r#"<itemref idref="raster"/>"#.repeat(MAX_PAGES + 1);
        reject(
            fixture(&package(image, &spine), &[("OPS/page.ppm", RED)])?,
            "too many EPUB image pages",
        );

        let wrapper = xhtml(&format!("<!--{}-->", " ".repeat(MAX_XML as usize)));
        reject(
            fixture(&package(ITEM, REF), &[(WRAPPER, wrapper.as_bytes())])?,
            "XML read limit exceeded",
        );

        let wrapper = xhtml(&format!(
            r#"<!--{}--><img src="../page.ppm"/>"#,
            " ".repeat((MAX_XML / 2) as usize)
        ));
        let repeated = REF.repeat((XML_BUDGET / (MAX_XML / 2)) as usize);
        reject(
            fixture(
                &package(ITEM, &repeated),
                &[(WRAPPER, wrapper.as_bytes()), ("OPS/page.ppm", RED)],
            )?,
            "XML read limit exceeded",
        );
        Ok(())
    }

    #[test]
    fn epub_local_urls_decode_once_and_reject_ambiguous_segments() {
        assert_eq!(
            resolve("", "OPS/book%20one.opf").unwrap(),
            "OPS/book one.opf"
        );
        assert_eq!(
            resolve("OPS/pages/p.xhtml", ".././%E7%B5%B5%252F%23.png").unwrap(),
            "OPS/絵%2F#.png"
        );
        for href in [
            "",
            "/x.png",
            "//host/x.png",
            "file:x.png",
            "a\\x.png",
            "a//x.png",
            "../../x.png",
            "%2e%2e/%2E%2E/x.png",
            "a%2Fx.png",
            "a%5Cx.png",
            "a%00.png",
            "a%.png",
            "a%FF.png",
            "a%ZZ.png",
            "a.png?b",
            "a.png#b",
            "a.png/.",
        ] {
            assert!(resolve("OPS/p.xhtml", href).is_err(), "{href:?}");
        }
    }
}
