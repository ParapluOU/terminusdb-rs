//! The spaces between text and the elements among it are content, wherever they are.
//!
//! The space before the last element was dropped where no text came after that
//! element, so "see <code>x</code>" was stored as "see<code>x</code>". Storing what
//! came back dropped the one before it, and so on.

use terminusdb_schema::json::ToJson;
use terminusdb_xsd::XsdModel;

const XSD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" elementFormDefault="qualified">
  <xs:element name="p">
    <xs:complexType mixed="true">
      <xs:sequence>
        <xs:element name="code" type="xs:string" minOccurs="0" maxOccurs="unbounded"/>
      </xs:sequence>
    </xs:complexType>
  </xs:element>
</xs:schema>
"#;

/// The document as its children were stored, written out again.
fn stored(xml: &str) -> String {
    let dir = tempfile::TempDir::new().expect("a temp dir");
    let path = dir.path().join("p.xsd");
    std::fs::write(&path, XSD).expect("the XSD is written");
    let model = XsdModel::from_file(&path, None::<&str>).expect("the schema loads");
    let json = model.parse_xml_to_instances_ordered(xml).expect("the document parses")[0].to_json();
    let mut out = String::from("<p>");
    for child in json["children"].as_array().expect("an ordered list of children") {
        for (key, value) in child.as_object().expect("a child is an object") {
            match (key.as_str(), value.as_str()) {
                ("text", Some(text)) => out.push_str(text),
                (key, Some(text)) if !key.starts_with('@') => out.push_str(&format!("<code>{text}</code>")),
                _ => {}
            }
        }
    }
    out + "</p>"
}

#[test]
fn a_space_before_an_element_stays_also_where_no_text_follows() {
    for xml in [
        "<p>see <code>x</code></p>",
        "<p><code>a</code> <code>b</code> <code>c</code></p>",
        "<p>one <code>a</code>; <code>b</code></p>",
        "<p>one <code>a</code> two</p>",
    ] {
        assert_eq!(stored(xml), xml);
    }
}

#[test]
fn the_whitespace_around_the_whole_of_it_is_still_dropped() {
    assert_eq!(stored("<p>\n  see\n  <code>x</code>\n</p>"), "<p>see <code>x</code></p>");
    assert_eq!(stored("<p>\n  <code>x</code> \n</p>"), "<p><code>x</code></p>");
    assert_eq!(stored("<p> see </p>"), "<p>see</p>");
}
