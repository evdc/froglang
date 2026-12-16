// src/parser.rs

use crate::frontend::grammar::Grammar;
use crate::frontend::lexer::{Lexer, LexerError};
use crate::frontend::tokens::{Spanned, Token};
use crate::frontend::expression::Expression;

// remember, errors don't have to track the token/expr they found instead of what they expected;
// they come with a Span, which accomplishes the same thing
#[derive(Debug, PartialEq, Clone)]
pub enum ParseError {
    ExpectedButFound(Token, Token),
    ExpectedExpression, // aka no prefix rule
    ExpectedOperator,   // aka no infix rule
    ExpectedIdentifier,
    LexError(LexerError),
    /// Emitted when a function type appears in annotation position without parentheses,
    /// e.g. `f : Int -> Int` or `let f: Int -> Int = ...`.
    /// Use parentheses: `f : (Int -> Int)` or `let f: (Int -> Int) = ...`.
    FunctionTypeNeedsParens,
    /// Emitted when the left-hand side of `=` isn't a plain identifier,
    /// e.g. `1 = 2` or `(a + b) = 3`.
    InvalidAssignmentTarget,
    Other(String)
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::ExpectedButFound(expected, found) =>
                write!(f, "expected {}, found {}", expected, found),
            ParseError::ExpectedExpression => write!(f, "expected an expression"),
            ParseError::ExpectedOperator    => write!(f, "expected an operator"),
            ParseError::ExpectedIdentifier  => write!(f, "expected an identifier"),
            ParseError::LexError(e)         => write!(f, "{}", e),
            ParseError::FunctionTypeNeedsParens =>
                write!(f, "a function type needs parentheses, e.g. `(A -> B)`"),
            ParseError::InvalidAssignmentTarget =>
                write!(f, "invalid assignment target"),
            ParseError::Other(msg) => write!(f, "{}", msg),
        }
    }
}

// similar pattern to LexResult
pub type ParseResult = Result<Spanned<Expression>, Spanned<ParseError>>;


#[repr(u8)]
#[derive(Debug, PartialEq, PartialOrd, Clone, Copy)]
pub enum Precedence {
    None = 0,
    Assign,
    TypeAnnotation,
    /// `x catch y` — a new rung between `TypeAnnotation` and `Range`: it
    /// binds looser than `Range`/`Or`/`And`/etc. but tighter than `Assign`,
    /// so `let x = f() catch 0` parses `f() catch 0` as the let's value.
    Catch,
    Or,
    And,
    Equality,
    Comparison,
    /// `..` — sits between `Comparison` and `Term` so `3 in 0..10` and
    /// `x < 0..10` read the range as one operand without parens: a
    /// comparison-precedence operator's right side is parsed one rung
    /// tighter than itself (`Precedence::next`), which lands here.
    /// Looser than `Term`/`Factor`/etc. so `0..n+1` still takes the whole
    /// arithmetic expression as the range's end.
    Range,
    Term,
    Factor,
    Unary,
    Call,
    Primary
}

impl Precedence {
    pub fn next(self) -> Self {
        match self {
            Precedence::None => Precedence::Assign,
            Precedence::Assign => Precedence::TypeAnnotation,
            Precedence::TypeAnnotation => Precedence::Catch,
            Precedence::Catch => Precedence::Or,
            Precedence::Or => Precedence::And,
            Precedence::And => Precedence::Equality,
            Precedence::Equality => Precedence::Comparison,
            Precedence::Comparison => Precedence::Range,
            Precedence::Range => Precedence::Term,
            Precedence::Term => Precedence::Factor,
            Precedence::Factor => Precedence::Unary,
            Precedence::Unary => Precedence::Call,
            Precedence::Call => Precedence::Primary,
            Precedence::Primary => Precedence::Primary,
        }
    }
}

pub struct Parser<'a> {
    lexer: Lexer<'a>,
    pub current_token: Spanned<Token>,
    errors: Vec<Spanned<ParseError>>,
    /// While true, `continue_expression` treats `:` as having no infix rule
    /// (rather than firing `Grammar::type_annotation`) — set around the
    /// element list of a `[...]` literal so `["a": 1]` isn't swallowed as
    /// type ascription (`Grammar::tuple`), and reset to `false` around any
    /// nested `(...)`/`{...}` group (`Grammar::grouping`/`call`/
    /// `block_expr`) so ascription keeps working there, e.g. `[(x: Int)]`.
    colon_suppressed: bool,
}

impl<'a> Parser<'a> {
    pub fn new(input: &'a str) -> Self {
        Parser::from_lexer(Lexer::new(input))
    }

    fn from_lexer(mut lexer: Lexer<'a>) -> Self {
        let mut errors = Vec::new();
        // If the very first token is a lex error, record it and seed EOF so
        // parsing can proceed (and immediately halt) instead of panicking.
        let current_token = match lexer.next_token() {
            Ok(t) => t,
            Err(err) => {
                let span = err.span;
                errors.push(err.map(ParseError::LexError));
                Spanned::new(Token::EOF, span.start, span.end)
            }
        };
        Parser {
            lexer,
            current_token,
            errors,
            colon_suppressed: false,
        }
    }

    pub fn parse(input: &'a str) -> Result<Spanned<Expression>, Vec<Spanned<ParseError>>> {
        Parser::parse_with(Parser::new(input))
    }

    /// `parse`, but for frog *notation* rather than frog source: `${` in a
    /// string literal is two ordinary characters here. See
    /// `Lexer::for_data` — `runtime::read` is the caller.
    pub fn parse_data(input: &'a str) -> Result<Spanned<Expression>, Vec<Spanned<ParseError>>> {
        Parser::parse_with(Parser::from_lexer(Lexer::for_data(input)))
    }

    fn parse_with(mut p: Parser<'a>) -> Result<Spanned<Expression>, Vec<Spanned<ParseError>>> {
        let block = p.block().unwrap();
        if p.errors.is_empty() {
            Ok(block)
        } else {
            Err(p.errors)
        }
    }

    /// One expression parsed out of a substring of a larger file, reporting
    /// spans as though it were still at `start` in that file — the inside of
    /// a `${...}` (`Grammar::interp_string`).
    ///
    /// Unlike `parse`, trailing input is an error rather than the start of a
    /// second statement: `${a b}` has no reading, and saying so beats
    /// silently keeping `a`.
    pub fn fragment(input: &'a str, start: crate::frontend::tokens::Position) -> ParseResult {
        let mut p = Parser::from_lexer(Lexer::new_at(input, start));
        let parsed = p.expression(Precedence::Assign);
        // A lex error seeds `errors` and leaves the token stream at EOF, so
        // it has to be preferred over whatever `expression` then reported.
        if let Some(err) = p.errors.first() { return Err(err.clone()); }
        let expr = parsed?;
        if !p.check(&Token::EOF) {
            return Err(p.current_token.clone().map(|t| ParseError::ExpectedButFound(Token::EOF, t)));
        }
        Ok(expr)
    }

    pub fn block(&mut self) -> ParseResult {
        let mut exprs = vec![];
        let start = self.current_token.span;
        while !self.check(&Token::EOF) {
            // Skip blank lines (including comment-only lines, which emit a
            // bare Newline) and any run of `;`, so `a;; b` and `a;\nb` are
            // as unremarkable at the top level as they are inside `{ }`.
            self.skip_newlines_and_semicolons();
            if self.check(&Token::EOF) { break; }
            // `#ann` before a statement forward-attaches to it
            // (`plans/DATA.md` Stage 6) — must be peeled off here, before
            // `statement`, since `#` has no expression-prefix rule of its
            // own and would otherwise just be a parse error.
            let leading = match Grammar::leading_annotations(self) {
                Ok(a) => a,
                Err(err) => {
                    self.errors.push(err);
                    self.synchronize();
                    let _ = self.advance();
                    continue;
                }
            };
            let maybe_expr = self.statement();
            match maybe_expr {
                Ok(expr) => exprs.push(Expression::decorate(leading, expr)),
                Err(err) => {
                    self.errors.push(err);
                    self.synchronize();     // leaves us pointing at a newline
                    let _ = self.advance(); // consume that
                }
            }
        }
        Ok(Spanned::new(Expression::Block(exprs), start.start, self.current_token.span.end))
    }

    pub fn statement(&mut self) -> ParseResult {
        // at the start, only expression statements are supported
        let expr = self.expression(Precedence::Assign)?;
        // `#ann` immediately after (same line) backward-attaches to what
        // was just parsed — the other half of Stage 6's attachment rule.
        // Must run before the EOF/`;`/Newline check below: a trailing `#`
        // is neither of those.
        let trailing = Grammar::trailing_annotations(self)?;
        let expr = Expression::decorate(trailing, expr);
        // the final newline should be able to be elided
        if self.check(&Token::EOF) {
            return Ok(expr);
        }
        // `;` separates statements exactly as a newline does — the same two
        // separators `Grammar::block_expr` accepts inside `{ }`, which the
        // top level had no reason to be stricter than. `block`'s loop eats
        // any further run of separators, so `a; b`, `a;; b` and `a;\nb` all
        // land here with one to consume.
        if self.check(&Token::Semicolon) {
            let _ = self.advance()?;
            return Ok(expr);
        }
        self.consume(Token::Newline)?;
        Ok(expr)
    }

    /// A comma-(or other-`separator`-)delimited expression list, bounded by
    /// an explicit `terminator` token (e.g. `(...)`'s `)`, `[...]`'s `]`).
    /// Because the terminator is unambiguous, newlines around elements are
    /// always safe to skip here — unlike top-level statements, nothing
    /// inside an open paren/bracket could be mistaken for the start of a
    /// new statement — so this list (and therefore any call args, struct
    /// constructor args, and list/tuple literals) may freely span multiple
    /// lines.
    pub fn expression_list(&mut self, separator: &Token, terminator: &Token) -> Vec<Spanned<Expression>> {
        let mut exprs = Vec::new();
        self.skip_newlines();

        // Handle empty list: if current token is already the terminator (e.g., "[]")
        if self.check(terminator) {
            return exprs; // Return empty vector
        }

        loop {
            // Check for terminator or EOF *before* trying to parse an expression.
            if self.check(terminator) || self.check(&Token::EOF) {
                break;
            }

            let maybe_expr = self.expression(Precedence::Assign);
            match maybe_expr {
                Ok(expr) => exprs.push(expr),
                Err(err) => {
                    // An error occurred while parsing an expression.
                    self.errors.push(err);
                    // return exprs;
                }
            };

            self.skip_newlines();

            // After an expression, expect a separator or the terminator.
            if self.check(terminator) {
                // Next token is the terminator (e.g., ']'), which is valid
                break;
            } else if !self.check(separator) {
                // Next token is neither the separator nor the terminator - this is an error!
                let err = self.current_token.clone().map(|t|
                    ParseError::ExpectedButFound(separator.clone(), t)
                );
                self.errors.push(err);
                // Don't return early - let the outer parsing function handle this error
                return exprs;
            }

            // Consume the separator and continue
            let _ = self.advance();
            self.skip_newlines();
        }
        exprs
    }

    /// Continues an `expression_list`-style parse when the first element
    /// was already parsed by the caller — `Grammar::tuple` must parse one
    /// element before it can tell a list literal from a dict literal, so it
    /// can't call `expression_list` itself. Mirrors that function's loop
    /// (from just after the first element) so a bad later element records
    /// an error and lets parsing continue, instead of aborting the whole
    /// literal via `?`.
    pub(crate) fn continue_expression_list(&mut self, first: Spanned<Expression>, separator: &Token, terminator: &Token) -> Vec<Spanned<Expression>> {
        let mut exprs = vec![first];
        loop {
            self.skip_newlines();

            if self.check(terminator) {
                break;
            } else if !self.check(separator) {
                let err = self.current_token.clone().map(|t|
                    ParseError::ExpectedButFound(separator.clone(), t)
                );
                self.errors.push(err);
                return exprs;
            }

            let _ = self.advance(); // consume the separator
            self.skip_newlines();
            if self.check(terminator) { break; } // trailing separator

            match self.expression(Precedence::Assign) {
                Ok(expr) => exprs.push(expr),
                Err(err) => self.errors.push(err),
            }
        }
        exprs
    }

    pub fn expression(&mut self, precedence: Precedence) -> ParseResult {
        let token = self.advance()?;

        let rule = Grammar::get_parse_rule(&token);
        let prefix = rule.prefix.unwrap_or(Grammar::prefix_error);
        let left = prefix(self, token)?;

        self.continue_expression(left, precedence)
    }

    /// The infix half of `expression`, resumable from an already-parsed
    /// `left`. `Grammar::mut_prefix` uses it to pick up the `.field` /
    /// `[index]` steps of a `mut` argument's place at `Precedence::Call`,
    /// without swallowing the `,` or `)` that ends the argument.
    pub fn continue_expression(&mut self, mut left: Spanned<Expression>, precedence: Precedence) -> ParseResult {
        loop {
            if self.colon_suppressed && matches!(self.current_token.item, Token::Colon) {
                break;
            }
            // Line joining, outside brackets: `.` and `catch` have no
            // prefix rule, so a line that *starts* with one cannot be a new
            // statement — it continues the expression above (method
            // chains, a `catch` on its own line). Any other token after a
            // newline leaves the newline to end the statement.
            if self.check(&Token::Newline)
                && !self.peek_past_newlines_is(&Token::Dot)
                && !self.peek_past_newlines_is(&Token::Catch)
            {
                break;
            }
            let rule = Grammar::get_parse_rule(&self.current_token);
            if precedence > rule.precedence { break; }
            let token = self.advance()?;
            left = (rule.infix)(self, token, left, rule.precedence)?;
        }
        Ok(left)
    }

    /// Run `f` with `colon_suppressed` set to `val` for its duration,
    /// restoring the previous value afterward regardless of how `f`
    /// returns (including via `?`) — see `colon_suppressed`'s doc comment.
    pub fn with_colon_suppressed<T>(
        &mut self,
        val: bool,
        f: impl FnOnce(&mut Parser<'a>) -> Result<T, Spanned<ParseError>>,
    ) -> Result<T, Spanned<ParseError>> {
        let prev = self.colon_suppressed;
        self.colon_suppressed = val;
        let result = f(self);
        self.colon_suppressed = prev;
        result
    }

    fn synchronize(&mut self) {
        // After an error, advance to the next statement or scope boundary, ignoring tokens/errors along the way,
        // then resume parsing.
        loop {
            match self.lexer.next_token() {
                Ok(t) => {
                    if matches!(t.item, Token::EOF | Token::Newline | Token::Comma) {
                        self.current_token = t;
                        break;
                    }
                },
                Err(err) => self.errors.push(err.map(ParseError::LexError)),
            }
        }
    }

    pub fn advance(&mut self) -> Result<Spanned<Token>, Spanned<ParseError>> {
        // we can skip the clone by doing a mem::replace with a dummy token perhaps
        // *** If this fn encounters a lexer error, it should skip to the next valid *token*
        // but not to the *end of the expression* aka synchronize. do that at higher level!
        let prev = self.current_token.clone();
        // n.b. we do NOT call synchronize here! just report the error and let
        // the caller decide.
        self.current_token = self.lexer.next_token().map_err(|e| e.map(ParseError::LexError))?;
        Ok(prev)
    }

    pub fn consume(&mut self, expected: Token) -> Result<Spanned<Token>, Spanned<ParseError>> {
        let found = self.advance()?;
        if found.item == expected {
            Ok(found)
        } else {
            let err = found.map(|t| ParseError::ExpectedButFound(expected, t));
            self.errors.push(err.clone());
            Err(err)
        }
    }

    pub fn identifier(&mut self) -> Result<Spanned<Token>, Spanned<ParseError>> {
        // this is separate from consume so we don't have to construct a dummy String to pass in
        let found = self.advance()?;
        match found.item {
            Token::Identifier(_) => Ok(found),
            _ => {
                let err = found.map(|_| ParseError::ExpectedIdentifier);
                self.errors.push(err.clone());
                Err(err)
            }
        }
    }
 
    #[inline]
    pub fn check(&mut self, expected: &Token) -> bool {
        self.current_token.item == *expected
    }

    /// Whether a line break separates the current token from the one before
    /// it even though no `Newline` token was emitted — the lexer's
    /// line-joining rule suppresses them inside `(`/`[` (`Lexer::brackets`).
    pub fn current_starts_joined_line(&self) -> bool {
        self.lexer.joined_line
    }

    pub fn skip_newlines(&mut self) {
        while self.check(&Token::Newline) {
            let _ = self.advance();
        }
    }

    /// Both statement separators, as `Grammar::block_expr`'s own loop treats
    /// them — for constructs with a brace-delimited list of declarations
    /// (`Grammar::trait_decl`) that need the same tolerance without
    /// `block_expr`'s expression semantics.
    pub fn skip_newlines_and_semicolons(&mut self) {
        while self.check(&Token::Newline) || self.check(&Token::Semicolon) {
            let _ = self.advance();
        }
    }

    /// Snapshot parser state (current token + lexer position) for a later
    /// `restore` — a general one-token(-or-more)-of-lookahead-with-rollback
    /// primitive, e.g. for `Grammar::field_list`'s "was that identifier a
    /// field name or the start of a bare positional type?" check.
    /// Parser state to `restore` to, for speculative parsing — including
    /// how many errors were recorded, since `consume`/`identifier` record
    /// one as well as returning it, and a rolled-back attempt's errors
    /// must not outlive it.
    pub fn snapshot(&self) -> (Lexer<'a>, Spanned<Token>, usize) {
        (self.lexer.clone(), self.current_token.clone(), self.errors.len())
    }

    pub fn restore(&mut self, snapshot: (Lexer<'a>, Spanned<Token>, usize)) {
        self.lexer = snapshot.0;
        self.current_token = snapshot.1;
        self.errors.truncate(snapshot.2);
    }

    /// Look past any newlines to see whether `expected` follows, without
    /// committing to skipping them: if it does, the newlines (and any
    /// leading whitespace-only lines) are consumed and this returns `true`;
    /// if it doesn't, parser state is rolled back to exactly where it
    /// started (still sitting on the first `Newline`) and this returns
    /// `false`. Used where a newline is ambiguous between "this statement
    /// continues on the next line" and "this statement just ended" — e.g. a
    /// `data ... is` variant list, where a *leading* `|` on the next line
    /// should continue the list, but any other token means the declaration
    /// is over and the newline is an ordinary statement separator that must
    /// be left for the caller to consume.
    pub fn peek_past_newlines_is(&mut self, expected: &Token) -> bool {
        if !self.check(&Token::Newline) {
            return self.check(expected);
        }
        let saved_lexer = self.lexer.clone();
        let saved_token = self.current_token.clone();
        let saved_errors_len = self.errors.len();
        self.skip_newlines();
        if self.check(expected) {
            true
        } else {
            self.lexer = saved_lexer;
            self.current_token = saved_token;
            self.errors.truncate(saved_errors_len);
            false
        }
    }
}
