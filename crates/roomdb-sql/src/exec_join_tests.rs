use super::*;
use crate::ast::DataType;
use crate::bound_statement::BoundStatement;
use crate::column::Column;
use crate::in_memory_catalog::InMemoryCatalog;
use crate::table::Table;

fn table(name: &str, columns: &[&str]) -> Table {
    Table {
        name: name.to_owned(),
        columns: columns
            .iter()
            .enumerate()
            .map(|(position, column)| Column {
                name: (*column).to_owned(),
                data_type: DataType::Integer,
                nullable: position != 0,
                primary_key: position == 0,
                default: None,
            })
            .collect(),
    }
}

fn bound_select(sql: &str) -> BoundSelect {
    let mut catalog = InMemoryCatalog::new();
    catalog.add_table(table("a", &["id", "x", "y"]));
    catalog.add_table(table("b", &["id", "z"]));
    catalog.add_table(table("c", &["id", "w"]));
    let statement = crate::parse(sql).unwrap().remove(0);
    match crate::bind(&statement, &catalog).unwrap() {
        BoundStatement::Select(select) => *select,
        other => panic!("expected a SELECT, got {other:?}"),
    }
}

fn column(relation: usize, column: usize) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Column { relation, column },
        data_type: DataType::Integer,
    }
}

#[test]
fn offsets_follow_the_width_of_each_relation() {
    let select = bound_select("SELECT 1 FROM a JOIN b ON TRUE LEFT JOIN c ON TRUE");
    assert_eq!(offsets(select.from.as_ref().unwrap()), vec![0, 3, 5]);
}

#[test]
fn flatten_moves_each_column_to_its_offset_inside_every_expression_form() {
    let select = bound_select(
        "SELECT CASE WHEN c.w IN (a.y, b.z) THEN CAST(-b.z AS INTEGER) ELSE c.id END \
         FROM a JOIN b ON TRUE JOIN c ON b.z IS NULL",
    );
    let flat = flatten_select(&select, &offsets(select.from.as_ref().unwrap()));
    // Over the joined row, c.w is 6, a.y is 2, b.z is 4 and c.id is 5.
    let mut columns = Vec::new();
    collect_columns(&flat.projection[0].expr, &mut columns);
    assert_eq!(columns, vec![(0, 6), (0, 2), (0, 4), (0, 4), (0, 5)]);
    let on = flatten_expr(&select.from.as_ref().unwrap().joins[1].on, &[0, 3, 5]);
    let mut columns = Vec::new();
    collect_columns(&on, &mut columns);
    assert_eq!(columns, vec![(0, 4)]);
}

#[test]
fn a_grouped_select_keeps_its_group_row_expressions() {
    let select = bound_select(
        "SELECT b.z, COUNT(a.x) FROM a JOIN b ON b.z = a.x \
         GROUP BY b.z HAVING COUNT(a.x) > 0 ORDER BY b.z",
    );
    let flat = flatten_select(&select, &offsets(select.from.as_ref().unwrap()));
    // The key and the aggregate argument are over the FROM relations, so they move.
    let grouping = flat.grouping.as_ref().unwrap();
    assert_eq!(grouping.keys, vec![column(0, 4)]);
    assert_eq!(grouping.aggregates[0].arg, Some(column(0, 1)));
    // The select list, HAVING and ORDER BY are over the group row: slot 0 is the key, slot 1 the
    // count. They stay as the binder made them.
    assert_eq!(flat.projection, select.projection);
    assert_eq!(flat.order_by, select.order_by);
    assert_eq!(
        grouping.having,
        select.grouping.as_ref().unwrap().having.clone()
    );
}

fn collect_columns(expr: &BoundExpr, out: &mut Vec<(usize, usize)>) {
    match &expr.kind {
        BoundExprKind::Column { relation, column } => out.push((*relation, *column)),
        BoundExprKind::Literal(_) => {}
        BoundExprKind::Unary { expr, .. }
        | BoundExprKind::IsNull { expr, .. }
        | BoundExprKind::Cast { expr } => collect_columns(expr, out),
        BoundExprKind::Binary { left, right, .. } => {
            collect_columns(left, out);
            collect_columns(right, out);
        }
        BoundExprKind::In { expr, list, .. } => {
            collect_columns(expr, out);
            for item in list {
                collect_columns(item, out);
            }
        }
        BoundExprKind::Case {
            branches,
            else_result,
        } => {
            for when in branches {
                collect_columns(&when.condition, out);
                collect_columns(&when.result, out);
            }
            if let Some(else_result) = else_result {
                collect_columns(else_result, out);
            }
        }
        BoundExprKind::Aggregate { arg, .. } => {
            if let Some(arg) = arg {
                collect_columns(arg, out);
            }
        }
    }
}
