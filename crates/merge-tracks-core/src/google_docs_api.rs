//! Text-Extractor für JSON-Antworten der Google Docs API v1 (`documents.get`).
//!
//! Unterstützt sowohl Multi-Tab-Dokumente (`includeTabsContent=true` inkl.
//! verschachtelter `childTabs`) als auch das Legacy-Root-Feld `body`, Tabellen,
//! weiche Zeilenumbrüche (`\u{000B}`) und Smart Chips (`person`, `richLink`,
//! `dateElement`). Automatische Inhaltsverzeichnisse (`tableOfContents`) werden
//! bewusst übersprungen, damit sie die Kapitel-Erkennung nicht verfälschen.

use serde::Deserialize;

use crate::transcript::normalize_transcript_text;

/// Faktor für die zulässige Roh-JSON-Größe relativ zum Klartext-Limit (`FetchOptions::max_bytes`).
///
/// Google-Docs-API-Antworten enthalten pro Formatierungs-Run ausführliche JSON-Metadaten,
/// sodass ein > 10 MB großes Klartext-Dokument als JSON ein Vielfaches belegen kann.
pub const GOOGLE_DOCS_API_JSON_SIZE_FACTOR: usize = 8;

/// Maximale Rekursionstiefe für `childTabs` und verschachtelte Tabellen.
const MAX_RECURSION_DEPTH: usize = 32;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleDocsDocument {
    #[serde(default)]
    tabs: Vec<GoogleDocsTab>,
    #[serde(default)]
    body: Option<GoogleDocsBody>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleDocsTab {
    #[serde(default)]
    document_tab: Option<GoogleDocsDocumentTab>,
    #[serde(default)]
    child_tabs: Vec<GoogleDocsTab>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleDocsDocumentTab {
    #[serde(default)]
    body: Option<GoogleDocsBody>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleDocsBody {
    #[serde(default)]
    content: Vec<StructuralElement>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StructuralElement {
    #[serde(default)]
    paragraph: Option<Paragraph>,
    #[serde(default)]
    table: Option<Table>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Paragraph {
    #[serde(default)]
    elements: Vec<ParagraphElement>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParagraphElement {
    #[serde(default)]
    text_run: Option<TextRun>,
    #[serde(default)]
    person: Option<PersonElement>,
    #[serde(default)]
    rich_link: Option<RichLinkElement>,
    #[serde(default)]
    date_element: Option<DateElement>,
    #[serde(default)]
    horizontal_rule: Option<serde_json::Value>,
    #[serde(default)]
    page_break: Option<serde_json::Value>,
    #[serde(default)]
    column_break: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextRun {
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersonElement {
    #[serde(default)]
    person_properties: Option<PersonProperties>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersonProperties {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RichLinkElement {
    #[serde(default)]
    rich_link_properties: Option<RichLinkProperties>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RichLinkProperties {
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DateElement {
    #[serde(default)]
    date_element_properties: Option<DateElementProperties>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DateElementProperties {
    #[serde(default)]
    display_text: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Table {
    #[serde(default)]
    table_rows: Vec<TableRow>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TableRow {
    #[serde(default)]
    table_cells: Vec<TableCell>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TableCell {
    #[serde(default)]
    content: Vec<StructuralElement>,
}

/// Extrahiert normalisierten Klartext aus einer JSON-Antwort von `documents.get`.
///
/// Bei vorhandenen Tabs werden alle Tabs (inkl. verschachtelter `childTabs`) in
/// Tiefensuche-Reihenfolge (Pre-Order) zusammengeführt; leere Tabs werden übersprungen.
/// Fehlen `tabs`, wird als Fallback das Legacy-Feld `body` ausgewertet.
pub fn extract_text_from_google_docs_json(raw_json: &str) -> Result<String, serde_json::Error> {
    let doc: GoogleDocsDocument = serde_json::from_str(raw_json)?;
    let raw = if !doc.tabs.is_empty() {
        let mut tab_texts = Vec::new();
        collect_tabs_text(&doc.tabs, &mut tab_texts, 0);
        join_tab_texts(&tab_texts)
    } else if let Some(body) = &doc.body {
        extract_body_text(body)
    } else {
        String::new()
    };
    Ok(normalize_transcript_text(&raw))
}

fn collect_tabs_text(tabs: &[GoogleDocsTab], out: &mut Vec<String>, depth: usize) {
    if depth >= MAX_RECURSION_DEPTH {
        return;
    }
    for tab in tabs {
        if let Some(body) = tab.document_tab.as_ref().and_then(|dt| dt.body.as_ref()) {
            let text = extract_body_text(body);
            if !text.trim().is_empty() {
                out.push(text);
            }
        }
        collect_tabs_text(&tab.child_tabs, out, depth + 1);
    }
}

fn join_tab_texts(tab_texts: &[String]) -> String {
    if tab_texts.is_empty() {
        return String::new();
    }
    let mut joined = String::new();
    for (idx, chunk) in tab_texts.iter().enumerate() {
        if idx > 0 {
            joined.push_str("\n\n");
        }
        joined.push_str(chunk.trim_end_matches('\n'));
    }
    joined.push('\n');
    joined
}

fn extract_body_text(body: &GoogleDocsBody) -> String {
    let mut out = String::new();
    extract_structural_elements(&body.content, &mut out, 0);
    out
}

fn extract_structural_elements(elements: &[StructuralElement], out: &mut String, depth: usize) {
    if depth >= MAX_RECURSION_DEPTH {
        return;
    }
    for element in elements {
        if let Some(paragraph) = &element.paragraph {
            append_paragraph(paragraph, out);
        }
        if let Some(table) = &element.table {
            append_table(table, out, depth + 1);
        }
    }
}

fn append_table(table: &Table, out: &mut String, depth: usize) {
    for row in &table.table_rows {
        for cell in &row.table_cells {
            extract_structural_elements(&cell.content, out, depth);
        }
    }
}

fn append_paragraph(paragraph: &Paragraph, out: &mut String) {
    let mut line = String::new();
    for element in &paragraph.elements {
        append_paragraph_element(element, &mut line);
    }
    if !line.is_empty() && !line.ends_with('\n') {
        line.push('\n');
    }
    out.push_str(&line);
}

fn append_paragraph_element(element: &ParagraphElement, out: &mut String) {
    if let Some(run) = &element.text_run {
        push_text_run(&run.content, out);
        return;
    }
    if let Some(chip_text) = extract_smart_chip_text(element) {
        out.push_str(chip_text);
        return;
    }
    if is_line_separator_element(element) && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn push_text_run(content: &str, out: &mut String) {
    if content.contains('\u{000B}') {
        out.push_str(&content.replace('\u{000B}', "\n"));
    } else {
        out.push_str(content);
    }
}

fn extract_smart_chip_text(element: &ParagraphElement) -> Option<&str> {
    if let Some(person) = element
        .person
        .as_ref()
        .and_then(|p| p.person_properties.as_ref())
    {
        return person.name.as_deref().or(person.email.as_deref());
    }
    if let Some(link) = element
        .rich_link
        .as_ref()
        .and_then(|l| l.rich_link_properties.as_ref())
    {
        return link.title.as_deref();
    }
    element
        .date_element
        .as_ref()
        .and_then(|d| d.date_element_properties.as_ref())
        .and_then(|props| props.display_text.as_deref())
}

const fn is_line_separator_element(element: &ParagraphElement) -> bool {
    element.horizontal_rule.is_some()
        || element.page_break.is_some()
        || element.column_break.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text_paragraph(text: &str) -> serde_json::Value {
        json!({
            "paragraph": {
                "elements": [{ "textRun": { "content": text } }]
            }
        })
    }

    #[test]
    fn extracts_single_tab_and_legacy_root_body() {
        let tabbed = json!({
            "title": "Buch",
            "tabs": [{
                "tabProperties": { "tabId": "t.0", "title": "Haupttext" },
                "documentTab": {
                    "body": {
                        "content": [
                            { "sectionBreak": {} },
                            text_paragraph("Vorwort\n"),
                            text_paragraph("Erster Absatz.\n")
                        ]
                    }
                }
            }]
        });
        assert_eq!(
            extract_text_from_google_docs_json(&tabbed.to_string()).expect("tabbed"),
            "Vorwort\nErster Absatz.\n"
        );

        let legacy = json!({
            "body": {
                "content": [
                    text_paragraph("Kapitel 1\n"),
                    text_paragraph("Legacy-Text.\n")
                ]
            }
        });
        assert_eq!(
            extract_text_from_google_docs_json(&legacy.to_string()).expect("legacy"),
            "Kapitel 1\nLegacy-Text.\n"
        );
    }

    #[test]
    fn traverses_multitab_child_tabs_and_skips_empty_tabs() {
        let doc = json!({
            "tabs": [
                {
                    "tabProperties": { "tabId": "t.0", "title": "Vorwort" },
                    "documentTab": {
                        "body": { "content": [text_paragraph("Vorwort\n"), text_paragraph("Hallo.\n")] }
                    },
                    "childTabs": [
                        {
                            "tabProperties": { "tabId": "t.1", "title": "Leer" },
                            "documentTab": {
                                "body": { "content": [text_paragraph("   \n")] }
                            }
                        },
                        {
                            "tabProperties": { "tabId": "t.2", "title": "Kapitel 1" },
                            "documentTab": {
                                "body": { "content": [text_paragraph("Kapitel 1\n"), text_paragraph("Eins.\n\n")] }
                            }
                        }
                    ]
                },
                {
                    "tabProperties": { "tabId": "t.3", "title": "Kapitel 2" },
                    "documentTab": {
                        "body": { "content": [text_paragraph("Kapitel 2\n"), text_paragraph("Zwei.\n")] }
                    }
                }
            ]
        });

        let extracted = extract_text_from_google_docs_json(&doc.to_string()).expect("extract");
        assert_eq!(
            extracted,
            "Vorwort\nHallo.\n\nKapitel 1\nEins.\n\nKapitel 2\nZwei.\n"
        );
    }

    #[test]
    fn handles_split_runs_soft_breaks_tables_smart_chips_and_skips_toc() {
        let doc = json!({
            "tabs": [{
                "documentTab": {
                    "body": {
                        "content": [
                            {
                                "tableOfContents": {
                                    "content": [text_paragraph("Kapitel 1\n"), text_paragraph("Kapitel 2\n")]
                                }
                            },
                            {
                                "paragraph": {
                                    "elements": [
                                        { "textRun": { "content": "Kapitel ", "textStyle": { "bold": true } } },
                                        { "textRun": { "content": "1\u{000B}Zeile 2\n" } }
                                    ]
                                }
                            },
                            {
                                "paragraph": {
                                    "elements": [
                                        { "textRun": { "content": "Autor: " } },
                                        { "person": { "personProperties": { "name": "Ada", "email": "ada@example.org" } } },
                                        { "textRun": { "content": " am " } },
                                        { "dateElement": { "dateElementProperties": { "displayText": "2026-12-29" } } },
                                        { "textRun": { "content": " siehe " } },
                                        { "richLink": { "richLinkProperties": { "title": "Referenz" } } },
                                        { "horizontalRule": {} },
                                        { "textRun": { "content": "Danach" } }
                                    ]
                                }
                            },
                            {
                                "table": {
                                    "tableRows": [{
                                        "tableCells": [{
                                            "content": [text_paragraph("Tabellenzelle\n")]
                                        }]
                                    }]
                                }
                            }
                        ]
                    }
                }
            }]
        });

        let extracted = extract_text_from_google_docs_json(&doc.to_string()).expect("extract");
        assert!(!extracted.contains("Kapitel 2"));
        assert_eq!(
            extracted,
            "Kapitel 1\nZeile 2\nAutor: Ada am 2026-12-29 siehe Referenz\nDanach\nTabellenzelle\n"
        );
    }

    #[test]
    fn rejects_invalid_json_and_handles_empty_document() {
        assert!(extract_text_from_google_docs_json("{kaputt").is_err());
        assert_eq!(extract_text_from_google_docs_json("{}").expect("empty"), "");
    }
}
