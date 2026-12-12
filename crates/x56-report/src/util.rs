//! Utilidades auxiliares: fecha civil a partir del reloj del sistema y escape de texto XML.

/// Convierte un día juliano modificado (`days_since_epoch`) a una fecha civil (año, mes, día).
///
/// Implementa el algoritmo de Howard Hinnant (`civil_from_days`) para evitar depender de
/// `chrono`/`time`. Es determinista y apto para pruebas.
pub fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Fecha local de hoy en formato `AAAA-MM-DD`.
pub fn today_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Escapa los caracteres especiales de XML para poder insertarlos en texto SVG.
pub fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Divide un texto en líneas de, como máximo, `max_chars` caracteres, sin partir palabras.
pub fn wrap_text(input: &str, max_chars: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in input.split_whitespace() {
        if current.is_empty() {
            current = word.to_string();
        } else if current.chars().count() + 1 + word.chars().count() <= max_chars {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            current = word.to_string();
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_for_known_epoch() {
        // 1970-01-01 -> día 0.
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2000-01-01 -> día 10957.
        assert_eq!(civil_from_days(10_957), (2000, 1, 1));
    }

    #[test]
    fn xml_escape_covers_specials() {
        assert_eq!(xml_escape("a&b<c>\"d'e"), "a&amp;b&lt;c&gt;&quot;d&apos;e");
    }

    #[test]
    fn wrap_keeps_words_whole() {
        let lines = wrap_text("uno dos tres", 8);
        assert_eq!(lines, vec!["uno dos".to_string(), "tres".to_string()]);
    }
}
