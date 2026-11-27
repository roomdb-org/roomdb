use sqlparser::dialect::Dialect;

/// The RoomDB dialect. It accepts ASCII identifiers and double-quoted identifiers only. Anything
/// else, such as backticks or `$` names, is a tokenizer error.
#[derive(Debug)]
pub(crate) struct RoomDbDialect;

impl Dialect for RoomDbDialect {
    fn is_identifier_start(&self, ch: char) -> bool {
        ch.is_ascii_alphabetic() || ch == '_'
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        ch.is_ascii_alphanumeric() || ch == '_'
    }

    fn is_delimited_identifier_start(&self, ch: char) -> bool {
        ch == '"'
    }

    /// Lets `LIMIT offset, count` parse, so it can be refused by name rather than reported as a
    /// syntax error.
    fn supports_limit_comma(&self) -> bool {
        true
    }

    /// Lets a name start with a digit, such as `1abc`, so the tokenizer reads it as one word.
    /// [`refuse_lexical_forms`] then refuses it. Without this, sqlparser reads `1abc` as the
    /// number `1` with the alias `abc`.
    fn supports_numeric_prefix(&self) -> bool {
        true
    }

    /// Lets `0x1F`, `0o17` and `0b101` tokenize as numbers, so [`refuse_lexical_forms`] can refuse
    /// them by name. Without this they become blobs, the same as `x'1F'`, which stays a blob.
    fn supports_non_decimal_integer_literals(&self) -> bool {
        true
    }
}
