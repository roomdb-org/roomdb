use crate::ast::DataType;
use crate::bound_relation::BoundRelation;
use crate::error::{Error, Result};

/// The relations a column reference can name, in FROM order. A relation's position is the number
/// a bound column reference carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Scope {
    relations: Vec<BoundRelation>,
}

impl Scope {
    /// The relations in scope, in FROM order.
    pub(crate) fn relations(&self) -> &[BoundRelation] {
        &self.relations
    }

    /// Adds a relation at the end. Its qualifier must not already be in scope.
    pub(crate) fn push(&mut self, relation: BoundRelation) -> Result<()> {
        if self.position_of(&relation.qualifier).is_some() {
            return Err(Error::DuplicateRelation {
                name: relation.qualifier,
            });
        }
        self.relations.push(relation);
        Ok(())
    }

    /// The position of the relation with this qualifier.
    pub(crate) fn position_of(&self, qualifier: &str) -> Option<usize> {
        self.relations
            .iter()
            .position(|relation| relation.qualifier == qualifier)
    }

    /// Resolves a column reference to (relation position, column position, type).
    ///
    /// A qualified reference names one relation. An unqualified one must match exactly one
    /// column across all relations in scope.
    pub(crate) fn resolve(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<(usize, usize, DataType)> {
        match qualifier {
            Some(qualifier) => {
                let relation = self
                    .position_of(qualifier)
                    .ok_or_else(|| Error::UnknownTable {
                        name: qualifier.to_owned(),
                    })?;
                let table = &self.relations[relation].table;
                let column = table
                    .column_index(name)
                    .ok_or_else(|| Error::UnknownColumn {
                        table: Some(qualifier.to_owned()),
                        name: name.to_owned(),
                    })?;
                Ok((relation, column, table.columns[column].data_type))
            }
            None => {
                let mut found = None;
                for (relation, bound) in self.relations.iter().enumerate() {
                    if let Some(column) = bound.table.column_index(name) {
                        if found.is_some() {
                            return Err(Error::AmbiguousColumn {
                                name: name.to_owned(),
                            });
                        }
                        found = Some((relation, column, bound.table.columns[column].data_type));
                    }
                }
                found.ok_or_else(|| Error::UnknownColumn {
                    table: None,
                    name: name.to_owned(),
                })
            }
        }
    }
}

#[cfg(test)]
#[path = "scope_tests.rs"]
mod tests;
