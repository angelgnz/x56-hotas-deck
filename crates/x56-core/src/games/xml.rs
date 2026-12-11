//! Utilidades XML sin pérdidas compartidas entre adaptadores (`elite`, `star_citizen`,
//! `msfs`, `flightgear`, ...).
//!
//! No es un parser XML completo: localiza elementos por desplazamientos de bytes (spans)
//! para poder parchear archivos nativos de los simuladores preservando byte a byte todo lo
//! que no se modifica (comentarios, indentación, orden de atributos, BOM, etc.).
//!
//! Garantías:
//! - Ningún índice avanza un byte a ciegas antes de cortar un `&str`: el escaneo usa
//!   `char_indices()` / `len_utf8()` o solo se detiene en delimitadores ASCII, y todos los
//!   cortes usan `str::get` para que un desplazamiento inválido produzca un error en lugar
//!   de un `panic!` por frontera de carácter UTF-8.
//! - Se omiten `<!-- ... -->`, `<? ... ?>`, `<!DOCTYPE ...>` (con subconjunto interno
//!   `[...]`) y `<![CDATA[...]]>`, tanto fuera como dentro del cuerpo de los elementos.
//! - Se tolera un BOM UTF-8 inicial (`\u{FEFF}`).

use super::GameError;

/// Marca de orden de bytes UTF-8 (BOM) que algunos editores de Windows anteponen al XML.
pub const UTF8_BOM: char = '\u{FEFF}';

/// Desplazamientos (en bytes) de un elemento XML dentro del documento original.
///
/// - `full_start..full_end`: elemento completo (`<Tag ...>...</Tag>` o `<Tag ... />`).
/// - `full_start..open_end`: etiqueta de apertura.
/// - `name_start..name_end`: nombre de la etiqueta.
/// - `inner_start..inner_end`: contenido entre apertura y cierre (vacío si `self_closing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub name_start: usize,
    pub name_end: usize,
    pub open_end: usize,
    pub inner_start: usize,
    pub inner_end: usize,
    pub full_start: usize,
    pub full_end: usize,
    pub self_closing: bool,
}

/// Alias usado históricamente por el adaptador de Elite Dangerous.
pub type ElementSpan = Span;

impl Span {
    /// Nombre de la etiqueta (p. ej. `"Root"`).
    pub fn name<'a>(&self, xml: &'a str) -> &'a str {
        xml.get(self.name_start..self.name_end).unwrap_or("")
    }

    /// Texto de la etiqueta de apertura (`<Tag attr="..."` + `>` o `/>`).
    pub fn open_tag<'a>(&self, xml: &'a str) -> &'a str {
        xml.get(self.full_start..self.open_end).unwrap_or("")
    }

    /// Contenido interior sin las etiquetas de apertura/cierre.
    pub fn inner<'a>(&self, xml: &'a str) -> &'a str {
        xml.get(self.inner_start..self.inner_end).unwrap_or("")
    }

    /// Contenido interior recortado de espacios (cadena vacía si es autocerrado).
    pub fn inner_trimmed(&self, xml: &str) -> String {
        if self.self_closing {
            String::new()
        } else {
            self.inner(xml).trim().to_string()
        }
    }

    /// Texto completo del elemento.
    pub fn full<'a>(&self, xml: &'a str) -> &'a str {
        xml.get(self.full_start..self.full_end).unwrap_or("")
    }

    /// Valor (des-escapado) de un atributo de la etiqueta de apertura.
    pub fn attr(&self, xml: &str, attr_name: &str) -> Option<String> {
        extract_attr(self.open_tag(xml), attr_name)
    }
}

/// Devuelve `xml` sin el BOM UTF-8 inicial (si lo hubiera).
pub fn strip_utf8_bom(xml: &str) -> &str {
    xml.strip_prefix(UTF8_BOM).unwrap_or(xml)
}

/// Sufijo de `s` a partir del byte `i`, o `""` si `i` no es frontera de carácter / fuera de rango.
fn tail(s: &str, i: usize) -> &str {
    s.get(i..).unwrap_or("")
}

/// Avanza `i` sobre espacios ASCII (los únicos válidos como espacio en XML).
fn skip_ascii_ws(s: &str, i: usize) -> usize {
    let rest = tail(s, i);
    i + (rest.len()
        - rest
            .trim_start_matches(|c: char| c.is_ascii_whitespace())
            .len())
}

/// Longitud en bytes del nombre de etiqueta al inicio de `s`.
fn tag_name_len(s: &str) -> usize {
    s.find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        .unwrap_or(s.len())
}

fn invalid(msg: impl Into<String>) -> GameError {
    GameError::InvalidInput(msg.into())
}

/// Busca el `>` que cierra la etiqueta iniciada antes de `start`, ignorando `>` dentro de
/// valores entrecomillados. Devuelve el índice inmediatamente posterior al `>`.
pub fn find_tag_end(xml: &str, start: usize) -> Option<usize> {
    let rest = xml.get(start..)?;
    let mut quote: Option<char> = None;
    for (off, ch) in rest.char_indices() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '>' => return Some(start + off + 1),
                _ => {}
            },
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Escape / unescape
// ---------------------------------------------------------------------------

/// Escapa un valor para usarlo dentro de un atributo (`&`, `<`, `>`, `"`, `'`).
pub fn xml_escape_attr(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Escapa un valor para usarlo como texto de un elemento (`&`, `<`, `>`).
pub fn xml_escape_text(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let num = entity.strip_prefix('#')?;
            let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                num.parse::<u32>().ok()?
            };
            char::from_u32(code)
        }
    }
}

/// Des-escapa entidades XML predefinidas (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`) y
/// referencias numéricas (`&#65;`, `&#x41;`). Las entidades desconocidas se conservan tal cual.
pub fn xml_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(rest.get(..amp).unwrap_or(""));
        let after = tail(rest, amp + 1);
        if let Some(semi) = after.find(';') {
            if let Some(ch) = after.get(..semi).and_then(decode_entity) {
                out.push(ch);
                rest = tail(after, semi + 1);
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// Atributos
// ---------------------------------------------------------------------------

/// Atributo localizado dentro del texto de una etiqueta.
#[derive(Debug, Clone, Copy)]
struct AttrToken {
    name_start: usize,
    name_end: usize,
    /// Rango del valor sin comillas (si el atributo tiene `=`).
    value: Option<(usize, usize)>,
    /// `false` si el valor entrecomillado no se cerró.
    terminated: bool,
}

/// Resultado del escaneo de atributos de una etiqueta.
struct TagAttrs {
    attrs: Vec<AttrToken>,
    /// Índice del delimitador final (`/`, `?` o `>`), si existe.
    end: Option<usize>,
}

/// Tokeniza los atributos de `tag` (texto `<Tag ...>` o solo la lista de atributos).
fn scan_attrs(tag: &str) -> TagAttrs {
    let mut attrs = Vec::new();
    let mut i = 0usize;
    if let Some(after_lt) = tag.strip_prefix('<') {
        // Omite `?` de instrucciones de procesamiento (`<?xml ...?>`).
        let name_from = usize::from(after_lt.starts_with('?')) + 1;
        i = name_from + tag_name_len(tail(tag, name_from));
    }
    loop {
        i = skip_ascii_ws(tag, i);
        let Some(c) = tail(tag, i).chars().next() else {
            return TagAttrs { attrs, end: None };
        };
        if c == '>' || c == '/' || c == '?' {
            return TagAttrs {
                attrs,
                end: Some(i),
            };
        }
        let rest = tail(tag, i);
        let name_len = rest
            .find(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '=' | '>' | '/' | '"' | '\''))
            .unwrap_or(rest.len());
        if name_len == 0 {
            // Carácter suelto (`=`, comillas...) en XML mal formado: se omite.
            i += c.len_utf8();
            continue;
        }
        let name_start = i;
        let name_end = i + name_len;
        let mut token = AttrToken {
            name_start,
            name_end,
            value: None,
            terminated: true,
        };
        i = name_end;
        let j = skip_ascii_ws(tag, i);
        if tail(tag, j).starts_with('=') {
            let k = skip_ascii_ws(tag, j + 1);
            match tail(tag, k).chars().next() {
                Some(q @ ('"' | '\'')) => {
                    let vs = k + 1;
                    match tail(tag, vs).find(q) {
                        Some(off) => {
                            token.value = Some((vs, vs + off));
                            i = vs + off + 1;
                        }
                        None => {
                            token.value = Some((vs, tag.len()));
                            token.terminated = false;
                            attrs.push(token);
                            return TagAttrs { attrs, end: None };
                        }
                    }
                }
                Some(_) => {
                    // Valor sin comillas (no estándar): hasta espacio o `>`.
                    let rest = tail(tag, k);
                    let len = rest
                        .find(|ch: char| ch.is_ascii_whitespace() || ch == '>')
                        .unwrap_or(rest.len());
                    token.value = Some((k, k + len));
                    i = k + len;
                }
                None => {
                    i = k;
                }
            }
        }
        attrs.push(token);
    }
}

/// Extrae y des-escapa el valor de un atributo de una etiqueta (`<Tag a="1" b='2'>`).
///
/// Admite espacios alrededor de `=` y comillas simples o dobles; el nombre debe coincidir
/// exactamente (no por prefijo/sufijo).
pub fn extract_attr(tag_text: &str, attr_name: &str) -> Option<String> {
    scan_attrs(tag_text)
        .attrs
        .into_iter()
        .filter(|a| a.terminated)
        .find(|a| tag_text.get(a.name_start..a.name_end) == Some(attr_name))
        .and_then(|a| a.value)
        .and_then(|(vs, ve)| tag_text.get(vs..ve))
        .map(xml_unescape)
}

/// Reemplaza el valor de `attr_name` en la etiqueta de apertura, o lo inserta al final de la
/// lista de atributos (antes de `>` / `/>`, nunca después de `/`). El valor se escapa con
/// [`xml_escape_attr`]; se conservan las comillas y espaciado originales.
pub fn replace_or_insert_attr(open_tag: &str, attr_name: &str, value: &str) -> String {
    let escaped = xml_escape_attr(value);
    let scanned = scan_attrs(open_tag);

    if let Some(tok) = scanned
        .attrs
        .iter()
        .find(|a| open_tag.get(a.name_start..a.name_end) == Some(attr_name))
    {
        if let (Some((vs, ve)), true) = (tok.value, tok.terminated) {
            if let (Some(head), Some(rest)) = (open_tag.get(..vs), open_tag.get(ve..)) {
                return format!("{head}{escaped}{rest}");
            }
        } else if tok.value.is_none() {
            // Atributo sin valor (`<Tag flag>`): se convierte en `flag="valor"`.
            if let (Some(head), Some(rest)) =
                (open_tag.get(..tok.name_end), open_tag.get(tok.name_end..))
            {
                return format!("{head}=\"{escaped}\"{rest}");
            }
        }
    }

    let Some(end) = scanned.end else {
        return open_tag.to_string();
    };
    let (Some(before), Some(suffix)) = (open_tag.get(..end), open_tag.get(end..)) else {
        return open_tag.to_string();
    };
    let head = before.trim_end();
    let ws = before.get(head.len()..).unwrap_or("");
    format!("{head} {attr_name}=\"{escaped}\"{ws}{suffix}")
}

// ---------------------------------------------------------------------------
// Construcciones especiales y elementos
// ---------------------------------------------------------------------------

/// Busca `needle` a partir de `from` y devuelve el índice inmediatamente posterior.
fn end_after(xml: &str, from: usize, needle: &str, what: &str) -> Result<usize, GameError> {
    tail(xml, from)
        .find(needle)
        .map(|off| from + off + needle.len())
        .ok_or_else(|| invalid(format!("unterminated {what} at byte {from}")))
}

/// Omite `<!DOCTYPE ...>` incluyendo el subconjunto interno `[...]`, comillas y comentarios.
fn skip_doctype(xml: &str, pos: usize) -> Result<usize, GameError> {
    let mut i = pos + 2; // tras `<!`
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    while let Some(ch) = tail(xml, i).chars().next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            i += ch.len_utf8();
            continue;
        }
        if depth > 0 && tail(xml, i).starts_with("<!--") {
            i = end_after(xml, i + 4, "-->", "XML comment")?;
            continue;
        }
        if depth > 0 && tail(xml, i).starts_with("<?") {
            i = end_after(xml, i + 2, "?>", "processing instruction")?;
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '>' if depth == 0 => return Ok(i + 1),
            _ => {}
        }
        i += ch.len_utf8();
    }
    Err(invalid(format!("unterminated DOCTYPE at byte {pos}")))
}

/// Si en `pos` comienza un comentario, PI, DOCTYPE/declaración o CDATA, devuelve el índice
/// inmediatamente posterior a su final.
fn skip_special_at(xml: &str, pos: usize) -> Result<Option<usize>, GameError> {
    let rest = tail(xml, pos);
    if rest.starts_with("<!--") {
        return end_after(xml, pos + 4, "-->", "XML comment").map(Some);
    }
    if rest.starts_with("<![CDATA[") {
        return end_after(xml, pos + 9, "]]>", "CDATA section").map(Some);
    }
    if rest.starts_with("<?") {
        return end_after(xml, pos + 2, "?>", "processing instruction").map(Some);
    }
    if rest.starts_with("<!") {
        let is_doctype = rest
            .get(2..9)
            .is_some_and(|kw| kw.eq_ignore_ascii_case("DOCTYPE"));
        if is_doctype {
            return skip_doctype(xml, pos).map(Some);
        }
        return find_tag_end(xml, pos + 2)
            .map(Some)
            .ok_or_else(|| invalid(format!("unterminated XML declaration at byte {pos}")));
    }
    Ok(None)
}

/// Avanza `pos` sobre espacios, BOM, comentarios, PIs, DOCTYPE y secciones CDATA.
///
/// Devuelve error si `pos` no es frontera de carácter o una construcción no está terminada.
pub fn skip_ws_and_specials(xml: &str, mut pos: usize) -> Result<usize, GameError> {
    loop {
        if pos >= xml.len() {
            return Ok(pos);
        }
        let Some(rest) = xml.get(pos..) else {
            return Err(invalid(format!(
                "byte offset {pos} is not on a UTF-8 character boundary"
            )));
        };
        let trimmed = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == UTF8_BOM);
        pos += rest.len() - trimmed.len();
        match skip_special_at(xml, pos)? {
            Some(next) => pos = next,
            None => return Ok(pos),
        }
    }
}

/// Analiza el elemento cuya etiqueta de apertura comienza en `start` (debe ser `<`).
pub fn parse_element_at(xml: &str, start: usize) -> Result<Span, GameError> {
    let Some(rest) = xml.get(start..) else {
        return Err(invalid(format!("invalid element offset {start}")));
    };
    if !rest.starts_with('<') {
        return Err(invalid(format!("expected '<' at byte {start}")));
    }
    if matches!(rest.chars().nth(1), Some('/' | '!' | '?')) {
        return Err(invalid(format!(
            "expected element start tag at byte {start}"
        )));
    }
    let tag_end = find_tag_end(xml, start + 1)
        .ok_or_else(|| invalid(format!("unterminated tag at byte {start}")))?;
    let tag_slice = xml.get(start..tag_end).unwrap_or("");
    let self_closing = tag_slice.trim_end().ends_with("/>");

    let name_start = start + 1;
    let name_end = name_start + tag_name_len(xml.get(name_start..tag_end).unwrap_or(""));
    if name_end == name_start {
        return Err(invalid(format!("empty tag name at byte {start}")));
    }
    let name = xml.get(name_start..name_end).unwrap_or("");

    if self_closing {
        return Ok(Span {
            name_start,
            name_end,
            open_end: tag_end,
            inner_start: tag_end,
            inner_end: tag_end,
            full_start: start,
            full_end: tag_end,
            self_closing: true,
        });
    }

    let mut cursor = tag_end;
    let mut depth = 1usize;
    while cursor < xml.len() {
        let Some(lt_rel) = tail(xml, cursor).find('<') else {
            break;
        };
        let pos = cursor + lt_rel;
        if let Some(next) = skip_special_at(xml, pos)? {
            cursor = next;
            continue;
        }
        let next_end = find_tag_end(xml, pos + 1)
            .ok_or_else(|| invalid(format!("unterminated tag at byte {pos}")))?;
        let slice = xml.get(pos..next_end).unwrap_or("");
        if let Some(close) = slice.strip_prefix("</") {
            let close_name = close.strip_suffix('>').unwrap_or(close).trim();
            if close_name == name {
                depth -= 1;
                if depth == 0 {
                    return Ok(Span {
                        name_start,
                        name_end,
                        open_end: tag_end,
                        inner_start: tag_end,
                        inner_end: pos,
                        full_start: start,
                        full_end: next_end,
                        self_closing: false,
                    });
                }
            }
        } else if !slice.trim_end().ends_with("/>") {
            let child = tail(slice, 1);
            if child.get(..tag_name_len(child)) == Some(name) {
                depth += 1;
            }
        }
        cursor = next_end;
    }

    Err(invalid(format!("unclosed <{name}> tag")))
}

/// Hijos directos (elementos) dentro del rango `range_start..range_end`, normalmente el
/// interior de un [`Span`]. Omite texto, comentarios, PIs y CDATA.
pub fn direct_children(
    xml: &str,
    range_start: usize,
    range_end: usize,
) -> Result<Vec<Span>, GameError> {
    let mut children = Vec::new();
    let mut pos = range_start;
    while pos < range_end {
        pos = skip_ws_and_specials(xml, pos)?;
        if pos >= range_end {
            break;
        }
        let rest = tail(xml, pos);
        if !rest.starts_with('<') {
            match xml.get(pos..range_end).and_then(|r| r.find('<')) {
                Some(next_lt) => {
                    pos += next_lt;
                    continue;
                }
                None => break,
            }
        }
        if rest.starts_with("</") {
            break;
        }
        let elem = parse_element_at(xml, pos)?;
        pos = elem.full_end;
        children.push(elem);
    }
    Ok(children)
}

/// Localiza y analiza el primer elemento `<expected_tag ...>` del documento, omitiendo BOM,
/// prólogo, comentarios, DOCTYPE y CDATA. El nombre debe coincidir exactamente: `<Root>` nunca
/// coincide con `<RootConfig>`.
pub fn find_root_element(xml: &str, expected_tag: &str) -> Result<Span, GameError> {
    let missing = || invalid(format!("missing <{expected_tag}> root element"));
    if expected_tag.is_empty() {
        return Err(missing());
    }
    let mut pos = skip_ws_and_specials(xml, 0)?;
    while pos < xml.len() {
        let rest = tail(xml, pos);
        if let Some(after) = rest
            .strip_prefix('<')
            .and_then(|r| r.strip_prefix(expected_tag))
        {
            let boundary_ok = after
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_whitespace() || c == '>' || c == '/');
            if boundary_ok {
                return parse_element_at(xml, pos);
            }
        }
        let step = rest.chars().next().map_or(1, char::len_utf8);
        let next = pos + step;
        match tail(xml, next).find('<') {
            Some(off) => pos = skip_ws_and_specials(xml, next + off)?,
            None => break,
        }
    }
    Err(missing())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_and_prolog_are_skipped() {
        let xml = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Root a=\"1\"/>\n";
        let root = find_root_element(xml, "Root").unwrap();
        assert_eq!(root.name(xml), "Root");
        assert!(root.self_closing);
        assert_eq!(root.attr(xml, "a").as_deref(), Some("1"));
        assert_eq!(strip_utf8_bom(xml).chars().next(), Some('<'));
        assert_eq!(skip_ws_and_specials(xml, 0).unwrap(), root.full_start);
    }

    #[test]
    fn non_ascii_inside_and_outside_tags() {
        let xml = "<?xml version=\"1.0\"?><!-- ñandú ✈ --><Root name=\"Señor ✈ ñ\">texto ñ ü \
                   <Child a='é'>ö</Child> ✈ €</Root>";
        let root = find_root_element(xml, "Root").unwrap();
        assert_eq!(root.attr(xml, "name").as_deref(), Some("Señor ✈ ñ"));
        assert!(root.full(xml).ends_with("</Root>"));
        let kids = direct_children(xml, root.inner_start, root.inner_end).unwrap();
        assert_eq!(kids.len(), 1);
        assert_eq!(kids[0].name(xml), "Child");
        assert_eq!(kids[0].attr(xml, "a").as_deref(), Some("é"));
        assert_eq!(kids[0].inner_trimmed(xml), "ö");

        // Desplazamiento en mitad de un carácter multibyte -> error, nunca panic.
        let mid = xml.find('ñ').unwrap() + 1;
        assert!(skip_ws_and_specials(xml, mid).is_err());
        assert!(parse_element_at(xml, mid).is_err());
        assert_eq!(find_tag_end(xml, mid), None);
    }

    #[test]
    fn cdata_inside_and_outside_elements() {
        let xml = "<![CDATA[ <Root/> ]]>\n<Root><![CDATA[ </Root> <Root> \"q\" 'a' > < ]]>\
                   <Child/><!-- </Root> --></Root><!-- trailing -->";
        let root = find_root_element(xml, "Root").unwrap();
        assert!(!root.self_closing);
        assert_eq!(root.full_end, xml.find("</Root><!-- trailing").unwrap() + 7);
        let kids = direct_children(xml, root.inner_start, root.inner_end).unwrap();
        assert_eq!(kids.len(), 1);
        assert_eq!(kids[0].name(xml), "Child");
        assert!(kids[0].self_closing);
    }

    #[test]
    fn doctype_with_internal_subset_is_skipped() {
        let xml = "<?xml version=\"1.0\"?>\n<!DOCTYPE Root [\n  <!ENTITY x \"a>b]\">\n  \
                   <!-- ] > -->\n  <!ELEMENT Root ANY>\n]>\n<Root k=\"v\"></Root>";
        let root = find_root_element(xml, "Root").unwrap();
        assert_eq!(root.attr(xml, "k").as_deref(), Some("v"));
        assert_eq!(root.inner(xml), "");

        let simple = "<!DOCTYPE PropertyList SYSTEM \"x.dtd\"><PropertyList/>";
        assert!(find_root_element(simple, "PropertyList").is_ok());
    }

    #[test]
    fn self_closing_root_and_attr_insertion_never_after_slash() {
        let xml = "<Root />";
        let root = find_root_element(xml, "Root").unwrap();
        assert!(root.self_closing);
        assert_eq!(root.inner(xml), "");
        assert!(direct_children(xml, root.inner_start, root.inner_end)
            .unwrap()
            .is_empty());

        assert_eq!(
            replace_or_insert_attr("<Root />", "a", "1"),
            "<Root a=\"1\" />"
        );
        assert_eq!(
            replace_or_insert_attr("<Root/>", "a", "1"),
            "<Root a=\"1\"/>"
        );
        assert_eq!(
            replace_or_insert_attr("<Root b=\"2\"/>", "a", "1"),
            "<Root b=\"2\" a=\"1\"/>"
        );
        assert_eq!(
            replace_or_insert_attr("<Root b='x/y'>", "a", "1"),
            "<Root b='x/y' a=\"1\">"
        );
        assert_eq!(
            replace_or_insert_attr("<Root flag>", "flag", "on"),
            "<Root flag=\"on\">"
        );
    }

    #[test]
    fn replace_attr_preserves_spacing_and_quotes() {
        let tag = "<Tag  a = 'x'  b=\"y\" xa=\"z\">";
        assert_eq!(
            replace_or_insert_attr(tag, "a", "new"),
            "<Tag  a = 'new'  b=\"y\" xa=\"z\">"
        );
        assert_eq!(extract_attr(tag, "a").as_deref(), Some("x"));
        assert_eq!(extract_attr(tag, "b").as_deref(), Some("y"));
        assert_eq!(extract_attr(tag, "xa").as_deref(), Some("z"));
        assert_eq!(extract_attr(tag, "x"), None);

        // Un nombre de atributo dentro de un valor no debe confundir la búsqueda.
        let tricky = "<Tag b='a=\"evil\"' a=\"ok\">";
        assert_eq!(extract_attr(tricky, "a").as_deref(), Some("ok"));
        assert_eq!(
            replace_or_insert_attr(tricky, "a", "fine"),
            "<Tag b='a=\"evil\"' a=\"fine\">"
        );
    }

    #[test]
    fn entity_roundtrip_and_escaping() {
        let original = "Tom & Jerry's \"Show\" <1>";
        let tag = replace_or_insert_attr("<Preset name=\"old\">", "name", original);
        assert_eq!(
            tag,
            "<Preset name=\"Tom &amp; Jerry&apos;s &quot;Show&quot; &lt;1&gt;\">"
        );
        assert_eq!(extract_attr(&tag, "name").as_deref(), Some(original));

        // Comillas simples existentes: el valor escapado sigue siendo válido.
        let single = replace_or_insert_attr("<P v='old'/>", "v", "it's");
        assert_eq!(single, "<P v='it&apos;s'/>");
        assert_eq!(extract_attr(&single, "v").as_deref(), Some("it's"));

        assert_eq!(
            xml_escape_text("a & <b> \"c\" 'd'"),
            "a &amp; &lt;b&gt; \"c\" 'd'"
        );
        assert_eq!(xml_escape_attr("&<>\"'"), "&amp;&lt;&gt;&quot;&apos;");
        assert_eq!(
            xml_unescape("&#65;&#x42;&#X43;&amp;&lt;&gt;&quot;&apos;"),
            "ABC&<>\"'"
        );
        assert_eq!(xml_unescape("a & b &foo; &#xZZ; &"), "a & b &foo; &#xZZ; &");
        assert_eq!(xml_unescape("ñ&#241;&#x2708;"), "ññ✈");
        assert_eq!(
            extract_attr("<K Key=\"Key_&#x41;\"/>", "Key").as_deref(),
            Some("Key_A")
        );
    }

    #[test]
    fn root_tag_prefix_never_matches_longer_name() {
        let xml = "<RootConfig x=\"1\"/><Root y=\"2\"/>";
        let root = find_root_element(xml, "Root").unwrap();
        assert_eq!(root.name(xml), "Root");
        assert_eq!(root.attr(xml, "y").as_deref(), Some("2"));

        assert!(find_root_element("<RootConfig/>", "Root").is_err());
        assert!(find_root_element("", "Root").is_err());
        assert!(find_root_element("<Root/>", "").is_err());
        assert!(find_root_element("<Root\n  a=\"1\">\n</Root>", "Root").is_ok());
    }

    #[test]
    fn nested_same_name_and_malformed_inputs() {
        let xml = "<A><A><B/></A><A/></A>";
        let a = parse_element_at(xml, 0).unwrap();
        assert_eq!(a.full_end, xml.len());
        let kids = direct_children(xml, a.inner_start, a.inner_end).unwrap();
        assert_eq!(kids.len(), 2);
        assert!(kids[1].self_closing);

        assert!(parse_element_at("<Root><Child></Root", 0).is_err());
        assert!(parse_element_at("<Root>", 0).is_err());
        assert!(parse_element_at("</Root>", 0).is_err());
        assert!(parse_element_at("text", 0).is_err());
        assert!(parse_element_at("<Root>", 99).is_err());
        assert!(skip_ws_and_specials("<!-- open", 0).is_err());
        assert!(skip_ws_and_specials("<![CDATA[ open", 0).is_err());
        assert!(skip_ws_and_specials("<!DOCTYPE x [ ", 0).is_err());
        assert_eq!(skip_ws_and_specials("  ", 0).unwrap(), 2);
        assert_eq!(skip_ws_and_specials("abc", 10).unwrap(), 10);
        assert_eq!(
            replace_or_insert_attr("<Broken a=\"1", "a", "2"),
            "<Broken a=\"1"
        );
        assert_eq!(extract_attr("<Broken a=\"1", "a"), None);
    }

    #[test]
    fn find_tag_end_skips_quoted_gt() {
        let xml = "<A b=\"x>y\" c='>'>rest";
        assert_eq!(find_tag_end(xml, 1), Some(xml.find("rest").unwrap()));
        assert_eq!(find_tag_end("<A b=\"open>", 1), None);
    }
}
