//! Query Language Lexer
//!
//! Tokenizes AQL (Aletheia Query Language) input strings into a stream of tokens.
//! This is the first stage of parsing - converting raw text into structured tokens
//! that the parser can work with.

use std::fmt;

/// A token in the AQL language.
///
/// Tokens are the fundamental building blocks of Aletheia Query Language (AQL).
/// They represent keywords, punctuation, operators, and literal values parsed
/// from the raw query string.
///
/// # Examples
///
/// ```rust
/// use aletheiadb::query::lexer::Token;
///
/// let token = Token::Match;
/// assert_eq!(format!("{}", token), "MATCH");
///
/// let id = Token::Identifier("Person".to_string());
/// assert_eq!(format!("{}", id), "Person");
/// ```
#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Keywords - Graph
    /// The `MATCH` keyword, used to specify graph patterns.
    Match,
    /// The `WHERE` keyword, used to filter results.
    Where,
    /// The `RETURN` keyword, used to specify what to return.
    Return,
    /// The `ORDER` keyword, used in `ORDER BY`.
    Order,
    /// The `BY` keyword, used in `ORDER BY` and `RANK BY`.
    By,
    /// The `LIMIT` keyword, used to limit the number of results.
    Limit,
    /// The `SKIP` keyword, used to skip a number of results.
    Skip,
    /// The `DISTINCT` keyword, used to return distinct results.
    Distinct,
    /// The `COUNT` keyword, used to count results.
    Count,
    /// The `ASC` keyword, used for ascending order.
    Asc,
    /// The `DESC` keyword, used for descending order.
    Desc,

    // Keywords - Logical
    /// The `AND` logical operator.
    And,
    /// The `OR` logical operator.
    Or,
    /// The `NOT` logical operator.
    Not,
    /// The `IN` operator, used for list membership.
    In,
    /// The `IS` operator, used for type checking or `IS NULL`.
    Is,
    /// The `NULL` literal value.
    Null,
    /// The `TRUE` boolean literal.
    True,
    /// The `FALSE` boolean literal.
    False,

    // Keywords - Vector
    /// The `SIMILAR` keyword, used in `SIMILAR TO`.
    Similar,
    /// The `TO` keyword, used in `SIMILAR TO` and `SIMILARITY TO`.
    To,
    /// The `USING` keyword, used to specify a distance metric.
    Using,
    /// The `FIND` keyword.
    Find,
    /// The `RANK` keyword, used in `RANK BY`.
    Rank,
    /// The `SIMILARITY` keyword, used for similarity scoring.
    Similarity,
    /// The `TOP` keyword, used to limit vector search results.
    Top,

    // Keywords - Temporal
    /// The `AS` keyword, used for aliasing and in `AS OF`.
    As,
    /// The `OF` keyword, used in `AS OF`.
    Of,
    /// The `BETWEEN` keyword, used for range checks.
    Between,

    // Keywords - String predicates
    /// The `EXISTS` predicate.
    Exists,
    /// The `CONTAINS` string predicate.
    Contains,
    /// The `STARTS` string predicate, used in `STARTS WITH`.
    Starts,
    /// The `ENDS` string predicate, used in `ENDS WITH`.
    Ends,
    /// The `WITH` keyword, used in `STARTS WITH` / `ENDS WITH`.
    With,

    // Keywords - Distance metrics
    /// The `COSINE` distance metric.
    Cosine,
    /// The `EUCLIDEAN` distance metric.
    Euclidean,
    /// The `DOT_PRODUCT` distance metric.
    DotProduct,

    // Punctuation
    /// Left parenthesis `(`.
    LeftParen,
    /// Right parenthesis `)`.
    RightParen,
    /// Left bracket `[`.
    LeftBracket,
    /// Right bracket `]`.
    RightBracket,
    /// Left brace `{`.
    LeftBrace,
    /// Right brace `}`.
    RightBrace,
    /// Colon `:`.
    Colon,
    /// Comma `,`.
    Comma,
    /// Dot `.`.
    Dot,
    /// Star `*`.
    Star,
    /// Dash `-`.
    Dash,

    // Arrow patterns for relationships
    /// Right arrow `->`.
    Arrow,
    /// Left arrow `<-`.
    LeftArrow,

    // Comparison operators
    /// Equal operator `=`.
    Eq,
    /// Not equal operator `<>` or `!=`.
    Ne,
    /// Less than operator `<`.
    Lt,
    /// Less than or equal operator `<=`.
    Le,
    /// Greater than operator `>`.
    Gt,
    /// Greater than or equal operator `>=`.
    Ge,

    // Literals
    /// An identifier (e.g., variable or label name).
    Identifier(String),
    /// A string literal.
    StringLiteral(String),
    /// An integer literal.
    IntegerLiteral(i64),
    /// A floating-point literal.
    FloatLiteral(f64),
    /// A query parameter (e.g., `$param`).
    Parameter(String),

    // End of file
    /// End of file marker.
    Eof,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Token::Match => write!(f, "MATCH"),
            Token::Where => write!(f, "WHERE"),
            Token::Return => write!(f, "RETURN"),
            Token::Order => write!(f, "ORDER"),
            Token::By => write!(f, "BY"),
            Token::Limit => write!(f, "LIMIT"),
            Token::Skip => write!(f, "SKIP"),
            Token::Distinct => write!(f, "DISTINCT"),
            Token::Count => write!(f, "COUNT"),
            Token::Asc => write!(f, "ASC"),
            Token::Desc => write!(f, "DESC"),
            Token::And => write!(f, "AND"),
            Token::Or => write!(f, "OR"),
            Token::Not => write!(f, "NOT"),
            Token::In => write!(f, "IN"),
            Token::Is => write!(f, "IS"),
            Token::Null => write!(f, "NULL"),
            Token::True => write!(f, "TRUE"),
            Token::False => write!(f, "FALSE"),
            Token::Similar => write!(f, "SIMILAR"),
            Token::To => write!(f, "TO"),
            Token::Using => write!(f, "USING"),
            Token::Find => write!(f, "FIND"),
            Token::Rank => write!(f, "RANK"),
            Token::Similarity => write!(f, "SIMILARITY"),
            Token::Top => write!(f, "TOP"),
            Token::As => write!(f, "AS"),
            Token::Of => write!(f, "OF"),
            Token::Between => write!(f, "BETWEEN"),
            Token::Exists => write!(f, "EXISTS"),
            Token::Contains => write!(f, "CONTAINS"),
            Token::Starts => write!(f, "STARTS"),
            Token::Ends => write!(f, "ENDS"),
            Token::With => write!(f, "WITH"),
            Token::Cosine => write!(f, "COSINE"),
            Token::Euclidean => write!(f, "EUCLIDEAN"),
            Token::DotProduct => write!(f, "DOT_PRODUCT"),
            Token::LeftParen => write!(f, "("),
            Token::RightParen => write!(f, ")"),
            Token::LeftBracket => write!(f, "["),
            Token::RightBracket => write!(f, "]"),
            Token::LeftBrace => write!(f, "{{"),
            Token::RightBrace => write!(f, "}}"),
            Token::Colon => write!(f, ":"),
            Token::Comma => write!(f, ","),
            Token::Dot => write!(f, "."),
            Token::Star => write!(f, "*"),
            Token::Dash => write!(f, "-"),
            Token::Arrow => write!(f, "->"),
            Token::LeftArrow => write!(f, "<-"),
            Token::Eq => write!(f, "="),
            Token::Ne => write!(f, "<>"),
            Token::Lt => write!(f, "<"),
            Token::Le => write!(f, "<="),
            Token::Gt => write!(f, ">"),
            Token::Ge => write!(f, ">="),
            Token::Identifier(s) => write!(f, "{}", s),
            Token::StringLiteral(s) => write!(f, "'{}'", s),
            Token::IntegerLiteral(n) => write!(f, "{}", n),
            Token::FloatLiteral(n) => write!(f, "{}", n),
            Token::Parameter(s) => write!(f, "${}", s),
            Token::Eof => write!(f, "EOF"),
        }
    }
}

/// Error type for lexer errors.
///
/// Indicates a syntax error or unexpected character encountered during tokenization.
/// Provides the exact position, line, and column where the lexer encountered invalid input.
///
/// # Examples
///
/// ```rust
/// use aletheiadb::query::lexer::Lexer;
///
/// // Missing an ending quote triggers a LexerError
/// let result = Lexer::tokenize("MATCH (n {name: 'Alice})");
/// assert!(result.is_err());
/// let error = result.unwrap_err();
/// assert_eq!(error.line, 1);
/// assert!(error.message.contains("Unterminated string"));
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct LexerError {
    /// Error message describing what went wrong.
    pub message: String,
    /// Byte position in the input where the error occurred (0-indexed).
    pub position: usize,
    /// Line number where the error occurred (1-indexed).
    pub line: usize,
    /// Column number where the error occurred (1-indexed).
    pub column: usize,
}

impl fmt::Display for LexerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Lexer error at line {}, column {}: {}",
            self.line, self.column, self.message
        )
    }
}

impl std::error::Error for LexerError {}

/// A lexer for the AQL query language.
///
/// The lexer takes a string input and converts it into a stream of [`Token`]s.
/// It handles whitespace skipping, comment processing, and token recognition.
///
/// # Examples
///
/// ```rust
/// use aletheiadb::query::lexer::{Lexer, Token};
///
/// let input = "MATCH (n) RETURN n";
/// let tokens = Lexer::tokenize(input).unwrap();
///
/// assert_eq!(tokens[0], Token::Match);
/// assert_eq!(tokens[2], Token::Identifier("n".to_string()));
/// ```
pub struct Lexer<'a> {
    input: &'a str,
    chars: std::iter::Peekable<std::str::CharIndices<'a>>,
    position: usize,
    line: usize,
    column: usize,
}

impl<'a> Lexer<'a> {
    /// Create a new lexer for the given input.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::query::lexer::Lexer;
    ///
    /// let _lexer = Lexer::new("MATCH (n)");
    /// ```
    pub fn new(input: &'a str) -> Self {
        Lexer {
            input,
            chars: input.char_indices().peekable(),
            position: 0,
            line: 1,
            column: 1,
        }
    }

    /// Tokenize the entire input and return a vector of tokens.
    ///
    /// This is a convenience method that creates a lexer and consumes it completely.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::query::lexer::{Lexer, Token};
    ///
    /// let tokens = Lexer::tokenize("RETURN 42").unwrap();
    /// assert_eq!(tokens.len(), 3); // RETURN, 42, EOF
    /// assert_eq!(tokens[0], Token::Return);
    /// assert_eq!(tokens[1], Token::IntegerLiteral(42));
    /// assert_eq!(tokens[2], Token::Eof);
    /// ```
    ///
    /// ⚡ Bolt Optimization: Uses `self.input.as_bytes().get(idx + 1)` for
    /// zero-cost lookahead when parsing comments (`--`, `//`, `/*`) and decimal
    /// numbers (`.`). This avoids cloning the `Peekable<CharIndices>` iterator
    /// on every token, eliminating significant overhead on the hot path while
    /// remaining perfectly safe since the targeted characters are single-byte ASCII.
    pub fn tokenize(input: &str) -> Result<Vec<Token>, LexerError> {
        let mut lexer = Lexer::new(input);
        let mut tokens = Vec::with_capacity(input.len() / 2 + 1);

        loop {
            let token = lexer.next_token()?;
            let is_eof = token == Token::Eof;
            tokens.push(token);
            if is_eof {
                break;
            }
        }

        Ok(tokens)
    }

    /// Get the next token from the input.
    ///
    /// Returns [`Token::Eof`] when the end of input is reached.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::query::lexer::{Lexer, Token};
    ///
    /// let mut lexer = Lexer::new("MATCH");
    /// let token = lexer.next_token().unwrap();
    /// assert_eq!(token, Token::Match);
    ///
    /// let eof = lexer.next_token().unwrap();
    /// assert_eq!(eof, Token::Eof);
    /// ```
    pub fn next_token(&mut self) -> Result<Token, LexerError> {
        self.skip_whitespace_and_comments()?;

        let Some(&(pos, ch)) = self.chars.peek() else {
            return Ok(Token::Eof);
        };

        self.position = pos;

        match ch {
            // Single character tokens
            '(' => {
                self.advance();
                Ok(Token::LeftParen)
            }
            ')' => {
                self.advance();
                Ok(Token::RightParen)
            }
            '[' => {
                self.advance();
                Ok(Token::LeftBracket)
            }
            ']' => {
                self.advance();
                Ok(Token::RightBracket)
            }
            '{' => {
                self.advance();
                Ok(Token::LeftBrace)
            }
            '}' => {
                self.advance();
                Ok(Token::RightBrace)
            }
            ':' => {
                self.advance();
                Ok(Token::Colon)
            }
            ',' => {
                self.advance();
                Ok(Token::Comma)
            }
            '.' => {
                self.advance();
                // Note: We don't support floats starting with . (like .5)
                // Use 0.5 instead. This allows us to parse 1..3 as range syntax.
                Ok(Token::Dot)
            }
            '*' => {
                self.advance();
                Ok(Token::Star)
            }
            '=' => {
                self.advance();
                Ok(Token::Eq)
            }

            // Multi-character operators
            '-' => self.read_dash_or_arrow(),
            '<' => self.read_less_than(),
            '>' => self.read_greater_than(),
            '!' => self.read_not_equal(),

            // String literals
            '\'' | '"' => self.read_string(),

            // Parameter
            '$' => self.read_parameter(),

            // Number or negative number
            '0'..='9' => self.read_number(),

            // Identifier or keyword
            'a'..='z' | 'A'..='Z' | '_' => self.read_identifier_or_keyword(),

            _ => Err(self.error(format!("Unexpected character: '{}'", ch))),
        }
    }

    fn advance(&mut self) -> Option<(usize, char)> {
        let result = self.chars.next();
        if let Some((_, ch)) = result {
            if ch == '\n' {
                self.line += 1;
                self.column = 1;
            } else {
                self.column += 1;
            }
        }
        result
    }

    fn skip_whitespace_and_comments(&mut self) -> Result<(), LexerError> {
        loop {
            // Skip whitespace
            while let Some(&(_, ch)) = self.chars.peek() {
                if ch.is_whitespace() {
                    self.advance();
                } else {
                    break;
                }
            }

            // Check for comments
            if let Some(&(idx, ch)) = self.chars.peek() {
                if ch == '-' {
                    // Check for -- comment
                    if self.input.as_bytes().get(idx + 1) == Some(&b'-') {
                        // Skip to end of line
                        self.advance(); // first -
                        self.advance(); // second -
                        while let Some(&(_, ch)) = self.chars.peek() {
                            if ch == '\n' {
                                self.advance();
                                break;
                            }
                            self.advance();
                        }
                        continue;
                    }
                } else if ch == '/' {
                    // Check for // or /* comment
                    if let Some(&next_byte) = self.input.as_bytes().get(idx + 1) {
                        if next_byte == b'/' {
                            // Skip to end of line
                            self.advance(); // first /
                            self.advance(); // second /
                            while let Some(&(_, ch)) = self.chars.peek() {
                                if ch == '\n' {
                                    self.advance();
                                    break;
                                }
                                self.advance();
                            }
                            continue;
                        } else if next_byte == b'*' {
                            // Skip to */
                            self.advance(); // /
                            self.advance(); // *
                            let mut found_end = false;
                            loop {
                                match self.advance() {
                                    Some((_, '*')) => {
                                        if let Some(&(_, '/')) = self.chars.peek() {
                                            self.advance();
                                            found_end = true;
                                            break;
                                        }
                                    }
                                    None => break,
                                    _ => {}
                                }
                            }
                            if !found_end {
                                return Err(self.error("Unterminated block comment".to_string()));
                            }
                            continue;
                        }
                    }
                }
            }
            break;
        }
        Ok(())
    }

    fn read_dash_or_arrow(&mut self) -> Result<Token, LexerError> {
        self.advance(); // consume '-'

        if let Some(&(_, ch)) = self.chars.peek() {
            match ch {
                '>' => {
                    self.advance();
                    return Ok(Token::Arrow);
                }
                '[' | '(' => {
                    // This is a relationship start, just return dash
                    return Ok(Token::Dash);
                }
                '0'..='9' => {
                    // Negative number
                    return self.read_negative_number();
                }
                _ => {}
            }
        }

        Ok(Token::Dash)
    }

    fn read_less_than(&mut self) -> Result<Token, LexerError> {
        self.advance(); // consume '<'

        if let Some(&(_, ch)) = self.chars.peek() {
            match ch {
                '=' => {
                    self.advance();
                    return Ok(Token::Le);
                }
                '>' => {
                    self.advance();
                    return Ok(Token::Ne);
                }
                '-' => {
                    self.advance();
                    return Ok(Token::LeftArrow);
                }
                _ => {}
            }
        }

        Ok(Token::Lt)
    }

    fn read_greater_than(&mut self) -> Result<Token, LexerError> {
        self.advance(); // consume '>'

        if let Some(&(_, '=')) = self.chars.peek() {
            self.advance();
            return Ok(Token::Ge);
        }

        Ok(Token::Gt)
    }

    fn read_not_equal(&mut self) -> Result<Token, LexerError> {
        self.advance(); // consume '!'

        if let Some(&(_, '=')) = self.chars.peek() {
            self.advance();
            return Ok(Token::Ne);
        }

        Err(self.error("Expected '=' after '!'".to_string()))
    }

    fn read_string(&mut self) -> Result<Token, LexerError> {
        let quote = self
            .advance()
            .map(|(_, c)| c)
            .ok_or_else(|| self.error("Unexpected EOF while reading string".to_string()))?;
        let mut value = String::new();

        loop {
            match self.advance() {
                Some((_, ch)) if ch == quote => {
                    // Check for escaped quote
                    if let Some(&(_, next_ch)) = self.chars.peek()
                        && next_ch == quote
                    {
                        value.push(quote);
                        self.advance();
                        continue;
                    }
                    break;
                }
                Some((_, '\\')) => {
                    // Handle escape sequences
                    match self.advance() {
                        Some((_, 'n')) => value.push('\n'),
                        Some((_, 't')) => value.push('\t'),
                        Some((_, 'r')) => value.push('\r'),
                        Some((_, '\\')) => value.push('\\'),
                        Some((_, ch)) if ch == quote => value.push(quote),
                        Some((_, ch)) => {
                            value.push('\\');
                            value.push(ch);
                        }
                        None => return Err(self.error("Unterminated string".to_string())),
                    }
                }
                Some((_, ch)) => value.push(ch),
                None => return Err(self.error("Unterminated string".to_string())),
            }
        }

        Ok(Token::StringLiteral(value))
    }

    fn read_parameter(&mut self) -> Result<Token, LexerError> {
        self.advance(); // consume '$'
        let mut name = String::new();

        while let Some(&(_, ch)) = self.chars.peek() {
            if ch.is_alphanumeric() || ch == '_' {
                name.push(ch);
                self.advance();
            } else {
                break;
            }
        }

        if name.is_empty() {
            return Err(self.error("Expected parameter name after '$'".to_string()));
        }

        Ok(Token::Parameter(name))
    }

    fn read_number(&mut self) -> Result<Token, LexerError> {
        let start_pos = self.position;
        let mut has_dot = false;
        let mut has_exp = false;

        while let Some(&(_, ch)) = self.chars.peek() {
            match ch {
                '0'..='9' => {
                    self.advance();
                }
                '.' if !has_dot && !has_exp => {
                    // Check if next char is a digit
                    if let Some(&(idx, _)) = self.chars.peek() {
                        if self
                            .input
                            .as_bytes()
                            .get(idx + 1)
                            .is_some_and(|b| b.is_ascii_digit())
                        {
                            has_dot = true;
                            self.advance();
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                'e' | 'E' if !has_exp => {
                    has_exp = true;
                    has_dot = true; // Exponent implies float
                    self.advance();
                    // Optional sign after exponent
                    if let Some(&(_, sign)) = self.chars.peek()
                        && (sign == '+' || sign == '-')
                    {
                        self.advance();
                    }
                }
                _ => break,
            }
        }

        let text = &self.input[start_pos..self.position + self.current_offset()];
        self.parse_number(text, has_dot)
    }

    fn read_negative_number(&mut self) -> Result<Token, LexerError> {
        // We already consumed the '-'
        // Update position to current location (the first digit) so read_number starts there
        if let Some(&(pos, _)) = self.chars.peek() {
            self.position = pos;
        }
        // Read the number and negate it
        let token = self.read_number()?;
        match token {
            Token::IntegerLiteral(n) => Ok(Token::IntegerLiteral(-n)),
            Token::FloatLiteral(f) => Ok(Token::FloatLiteral(-f)),
            _ => Err(self.error("Expected number after '-'".to_string())),
        }
    }

    fn current_offset(&self) -> usize {
        self.chars
            .clone()
            .next()
            .map(|(pos, _)| pos - self.position)
            .unwrap_or(self.input.len() - self.position)
    }

    fn parse_number(&self, text: &str, is_float: bool) -> Result<Token, LexerError> {
        if is_float {
            text.parse::<f64>()
                .map(Token::FloatLiteral)
                .map_err(|_| self.error(format!("Invalid float: {}", text)))
        } else {
            text.parse::<i64>()
                .map(Token::IntegerLiteral)
                .map_err(|_| self.error(format!("Invalid integer: {}", text)))
        }
    }

    fn read_identifier_or_keyword(&mut self) -> Result<Token, LexerError> {
        let start_pos = self.position;

        while let Some(&(_, ch)) = self.chars.peek() {
            if ch.is_alphanumeric() || ch == '_' {
                self.advance();
            } else {
                break;
            }
        }

        let end_pos = self
            .chars
            .peek()
            .map(|(pos, _)| *pos)
            .unwrap_or(self.input.len());
        let text = &self.input[start_pos..end_pos];

        Ok(keyword(text).unwrap_or_else(|| Token::Identifier(text.to_string())))
    }

    fn error(&self, message: String) -> LexerError {
        LexerError {
            message,
            position: self.position,
            line: self.line,
            column: self.column,
        }
    }
}

/// Length of the longest keyword, `DOT_PRODUCT`.
const MAX_KEYWORD_LEN: usize = 11;

/// The keyword that `text` spells in any letter case, or `None` for an
/// identifier.
fn keyword(text: &str) -> Option<Token> {
    // Unicode case mapping can turn a non-ASCII word into a keyword (`\u{17f}`
    // uppercases to `S`), so only ASCII words take the path without a heap
    // allocation.
    if !text.is_ascii() {
        return keyword_from_uppercase(text.to_uppercase().as_bytes());
    }
    let mut buffer = [0_u8; MAX_KEYWORD_LEN];
    let upper = buffer.get_mut(..text.len())?;
    upper.copy_from_slice(text.as_bytes());
    upper.make_ascii_uppercase();
    keyword_from_uppercase(upper)
}

fn keyword_from_uppercase(upper: &[u8]) -> Option<Token> {
    let token = match upper {
        b"MATCH" => Token::Match,
        b"WHERE" => Token::Where,
        b"RETURN" => Token::Return,
        b"ORDER" => Token::Order,
        b"BY" => Token::By,
        b"LIMIT" => Token::Limit,
        b"SKIP" => Token::Skip,
        b"DISTINCT" => Token::Distinct,
        b"COUNT" => Token::Count,
        b"ASC" => Token::Asc,
        b"DESC" => Token::Desc,
        b"AND" => Token::And,
        b"OR" => Token::Or,
        b"NOT" => Token::Not,
        b"IN" => Token::In,
        b"IS" => Token::Is,
        b"NULL" => Token::Null,
        b"TRUE" => Token::True,
        b"FALSE" => Token::False,
        b"SIMILAR" => Token::Similar,
        b"TO" => Token::To,
        b"USING" => Token::Using,
        b"FIND" => Token::Find,
        b"RANK" => Token::Rank,
        b"SIMILARITY" => Token::Similarity,
        b"TOP" => Token::Top,
        b"AS" => Token::As,
        b"OF" => Token::Of,
        b"BETWEEN" => Token::Between,
        b"EXISTS" => Token::Exists,
        b"CONTAINS" => Token::Contains,
        b"STARTS" => Token::Starts,
        b"ENDS" => Token::Ends,
        b"WITH" => Token::With,
        b"COSINE" => Token::Cosine,
        b"EUCLIDEAN" => Token::Euclidean,
        b"DOT_PRODUCT" => Token::DotProduct,
        _ => return None,
    };
    Some(token)
}

#[cfg(test)]
mod tests;
