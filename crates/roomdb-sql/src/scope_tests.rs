use super::*;
use crate::ast::DataType;
use crate::column::Column;
use crate::table::Table;

fn relation(qualifier: &str, columns: &[&str]) -> BoundRelation {
    BoundRelation {
        qualifier: qualifier.to_owned(),
        table: Table {
            name: qualifier.to_owned(),
            columns: columns
                .iter()
                .map(|name| Column {
                    name: (*name).to_owned(),
                    data_type: DataType::Integer,
                    nullable: true,
                    primary_key: false,
                    default: None,
                })
                .collect(),
        },
    }
}

#[test]
fn unqualified_name_in_two_relations_is_ambiguous() {
    let mut scope = Scope::default();
    scope.push(relation("a", &["id", "x"])).unwrap();
    scope.push(relation("b", &["id"])).unwrap();
    assert_eq!(
        scope.resolve(None, "id"),
        Err(Error::AmbiguousColumn {
            name: "id".to_owned()
        })
    );
    assert_eq!(scope.resolve(None, "x"), Ok((0, 1, DataType::Integer)));
}

#[test]
fn qualified_name_picks_its_relation() {
    let mut scope = Scope::default();
    scope.push(relation("a", &["id"])).unwrap();
    scope.push(relation("b", &["id", "y"])).unwrap();
    assert_eq!(
        scope.resolve(Some("b"), "id"),
        Ok((1, 0, DataType::Integer))
    );
    assert_eq!(scope.resolve(Some("b"), "y"), Ok((1, 1, DataType::Integer)));
}

#[test]
fn repeated_qualifier_is_refused_on_push() {
    let mut scope = Scope::default();
    scope.push(relation("a", &["id"])).unwrap();
    assert_eq!(
        scope.push(relation("a", &["other"])),
        Err(Error::DuplicateRelation {
            name: "a".to_owned()
        })
    );
}
