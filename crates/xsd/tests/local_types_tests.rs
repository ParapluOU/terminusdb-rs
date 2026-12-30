//! The type of an element declared in place, in the content of another type.

use terminusdb_schema::Schema;
use terminusdb_xsd::schema_generator::XsdToSchemaGenerator;
use terminusdb_xsd::schema_model::XsdSchema;

const XSD: &str = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:t" xmlns="urn:t" elementFormDefault="qualified">
  <xs:element name="costs" type="Costs"/>
  <xs:complexType name="Costs"><xs:sequence>
    <xs:element name="assets"><xs:complexType><xs:sequence>
      <xs:element name="position" maxOccurs="unbounded"><xs:complexType><xs:sequence>
        <xs:element name="value" type="xs:decimal"/>
      </xs:sequence></xs:complexType></xs:element>
    </xs:sequence></xs:complexType></xs:element>
    <xs:element name="services"><xs:complexType><xs:sequence>
      <xs:element name="position" maxOccurs="unbounded"><xs:complexType><xs:sequence>
        <xs:element name="provider" type="xs:string"/>
      </xs:sequence></xs:complexType></xs:element>
    </xs:sequence></xs:complexType></xs:element>
  </xs:sequence></xs:complexType>
</xs:schema>"#;

/// It has a class, also two levels down, and two that say different things have two.
#[test]
fn a_type_declared_in_place_has_a_class_at_every_depth() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("costs.xsd");
    std::fs::write(&path, XSD).unwrap();
    let xsd = XsdSchema::from_xsd_file(&path, None::<&str>).unwrap();
    let schemas = XsdToSchemaGenerator::new().generate(&xsd).unwrap();
    let known: Vec<&str> = schemas.iter().map(|schema| schema.class_name().as_str()).collect();

    for schema in &schemas {
        let (Schema::Class { id, properties, .. } | Schema::TaggedUnion { id, properties, .. }) = schema else { continue };
        for property in properties {
            let class = property.class.as_str();
            assert!(class.starts_with("xsd:") || known.contains(&class), "{id}.{} is a {class}, which is not among {known:?}", property.name);
        }
    }
    let positions = known.iter().filter(|id| id.starts_with("Position") && !id.ends_with("Child")).count();
    assert_eq!(positions, 2, "{known:?}");
}
