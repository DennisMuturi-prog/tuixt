//! Single source of truth for supported programming languages, project-root
//! discovery, tree-sitter grammars, and editor language labels.

use std::path::{Path, PathBuf};

use crate::fs::WorkspaceFs;

const C_PROJECT_MARKERS: &[&str] = &[
    "compile_commands.json",
    "compile_flags.txt",
    "CMakeLists.txt",
    "Makefile",
    "makefile",
    "GNUmakefile",
    "meson.build",
    ".clangd",
    ".git",
];

const JS_TS_PROJECT_MARKERS: &[&str] = &["tsconfig.json", "jsconfig.json", "package.json"];

const RUST_COMMENT_AND_STRING_KINDS: &[&str] = &[
    "comment",
    "line_comment",
    "block_comment",
    "string_literal",
    "raw_string_literal",
    "char_literal",
    "byte_string_literal",
    "raw_byte_string_literal",
];

const C_COMMENT_AND_STRING_KINDS: &[&str] = &[
    "comment",
    "string_literal",
    "system_lib_string",
    "char_literal",
];

const GO_COMMENT_AND_STRING_KINDS: &[&str] = &[
    "comment",
    "interpreted_string_literal",
    "raw_string_literal",
    "rune_literal",
];

const HTML_COMMENT_AND_STRING_KINDS: &[&str] = &["comment", "quoted_attribute_value"];

const CSS_COMMENT_AND_STRING_KINDS: &[&str] = &["comment", "string_value"];

const JS_TS_COMMENT_AND_STRING_KINDS: &[&str] = &["comment", "string", "template_string", "regex"];

const JS_TS_INTERPOLATION_KINDS: &[&str] = &["template_substitution"];

/// HTML tree-sitter highlights query ordered for last-capture-wins patching.
const HTML_HIGHLIGHTS_QUERY: &str = r#"
(doctype) @keyword
(tag_name) @tag
(erroneous_end_tag_name) @tag
(attribute_name) @tag.attribute
(attribute_value) @string
(quoted_attribute_value) @string
(entity) @escape
(comment) @comment

"=" @operator

(start_tag
  ["<" ">"] @tag.delimiter)
(end_tag
  ["</" ">"] @tag.delimiter)
(self_closing_tag
  ["<" "/>"] @tag.delimiter)
(erroneous_end_tag
  ["</" ">"] @tag.delimiter)
"#;

/// CSS tree-sitter highlights query ordered for last-capture-wins patching:
/// general selector and value captures appear before pseudo-selector,
/// attribute, custom-property, and unit captures so specific roles take
/// precedence over fallbacks.
const CSS_HIGHLIGHTS_QUERY: &str = r##"
; Selectors (general patterns first so specific overrides below win)

(tag_name) @tag
(nesting_selector) @tag
(universal_selector) @tag
(class_name) @type
(id_name) @label
(namespace_name) @type
(keyframes_name) @label

; Properties and values

(property_name) @property
(feature_name) @property
(plain_value) @constant
(keyword_query) @constant

; Specific selector, attribute, and custom-property overrides

(pseudo_element_selector
  "::"
  (tag_name) @attribute)
(pseudo_class_selector
  ":"
  (class_name) @attribute)
(attribute_name) @attribute
(attribute_selector
  (plain_value) @string)

((property_name) @variable
  (#match? @variable "^--"))
((plain_value) @variable
  (#match? @variable "^--"))

; Functions

(function_name) @function

; At-rules and keywords

[
  "@charset"
  "@import"
  "@keyframes"
  "@media"
  "@namespace"
  "@scope"
  "@supports"
] @keyword

(at_keyword) @keyword
(from) @keyword
(to) @keyword
(important) @keyword

; Literals

(string_value) @string
(escape_sequence) @escape
(color_value) @constant
(integer_value) @number
(float_value) @number
(unit) @type

; Operators

[
  "~"
  ">"
  "+"
  "-"
  "/"
  "="
  "^="
  "|="
  "~="
  "$="
  "*="
  "and"
  "or"
  "not"
  "only"
  "of"
] @operator

(binary_expression
  "*" @operator)

; Punctuation

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  ","
  "."
  ":"
  "::"
  ";"
] @punctuation.delimiter

(id_selector
  "#" @punctuation.delimiter)

; Comments

(comment) @comment
(js_comment) @comment
"##;

/// Go tree-sitter highlights query ordered for last-capture-wins patching:
/// generic identifier/field captures appear before function/method/parameter
/// captures so specific roles take precedence over fallbacks.
const GO_HIGHLIGHTS_QUERY: &str = r#"
; Identifiers (general patterns first so more specific captures below win)

(identifier) @variable
(field_identifier) @property
(type_identifier) @type
(label_name) @label

(parameter_declaration
  name: (identifier) @variable.parameter)
(variadic_parameter_declaration
  name: (identifier) @variable.parameter)

; Function and method definitions & calls

(function_declaration
  name: (identifier) @function)
(method_declaration
  name: (field_identifier) @function.method)
(method_elem
  name: (field_identifier) @function.method)

(call_expression
  function: (identifier) @function)
(call_expression
  function: (identifier) @function.builtin
  (#match? @function.builtin "^(append|cap|clear|close|complex|copy|delete|imag|len|make|max|min|new|panic|print|println|real|recover)$"))
(call_expression
  function: (selector_expression
    field: (field_identifier) @function.method))

; Operators

[
  "--"
  "-"
  "-="
  ":="
  "!"
  "!="
  "..."
  "*"
  "*="
  "/"
  "/="
  "&"
  "&&"
  "&="
  "&^"
  "&^="
  "%"
  "%="
  "^"
  "^="
  "+"
  "++"
  "+="
  "<-"
  "<"
  "<<"
  "<<="
  "<="
  "="
  "=="
  ">"
  ">="
  ">>"
  ">>="
  "|"
  "|="
  "||"
  "~"
] @operator

; Punctuation

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  ","
  "."
  ":"
  ";"
] @punctuation.delimiter

; Keywords

[
  "break"
  "case"
  "chan"
  "const"
  "continue"
  "default"
  "defer"
  "else"
  "fallthrough"
  "for"
  "func"
  "go"
  "goto"
  "if"
  "import"
  "interface"
  "map"
  "package"
  "range"
  "return"
  "select"
  "struct"
  "switch"
  "type"
  "var"
] @keyword

; Literals

[
  (interpreted_string_literal)
  (raw_string_literal)
  (rune_literal)
] @string

(escape_sequence) @escape

[
  (int_literal)
  (float_literal)
  (imaginary_literal)
] @number

[
  (true)
  (false)
  (nil)
  (iota)
] @constant.builtin

(comment) @comment
"#;

/// Shared JavaScript/TypeScript base highlight query ordered for last-capture-wins patching:
/// generic identifier/property/operator captures appear before function, method,
/// constructor, keyword, literal, and template-interpolation overrides.
macro_rules! js_common_highlights_query {
    () => {
        r#"
; Identifiers & properties (general patterns first so specific overrides win)

(identifier) @variable
(shorthand_property_identifier) @property
(shorthand_property_identifier_pattern) @variable
(property_identifier) @property
(private_property_identifier) @property
(statement_identifier) @label

((identifier) @type
  (#match? @type "^[A-Z]"))
((identifier) @constant
  (#match? @constant "^[A-Z][A-Z0-9_]+$"))

; Builtin variables & literals

[
  (this)
  (super)
] @variable.builtin

[
  (true)
  (false)
  (null)
  (undefined)
] @constant.builtin

(number) @number

; Parameters

(arrow_function
  parameter: (identifier) @variable.parameter)

; Function, method, and constructor definitions & calls

(function_declaration
  name: (identifier) @function)
(generator_function_declaration
  name: (identifier) @function)
(function_expression
  name: (identifier) @function)
(generator_function
  name: (identifier) @function)
(method_definition
  name: [
    (property_identifier)
    (private_property_identifier)
  ] @function.method)

(variable_declarator
  name: (identifier) @function
  value: [
    (function_expression)
    (arrow_function)
    (generator_function)
  ])
(assignment_expression
  left: (identifier) @function
  right: [
    (function_expression)
    (arrow_function)
    (generator_function)
  ])
(assignment_expression
  left: (member_expression
    property: (property_identifier) @function.method)
  right: [
    (function_expression)
    (arrow_function)
    (generator_function)
  ])
(pair
  key: (property_identifier) @function.method
  value: [
    (function_expression)
    (arrow_function)
    (generator_function)
  ])

(call_expression
  function: (identifier) @function)
(call_expression
  function: (member_expression
    property: [
      (property_identifier)
      (private_property_identifier)
    ] @function.method))

(new_expression
  constructor: (identifier) @constructor)
(new_expression
  constructor: (member_expression
    property: (property_identifier) @constructor))

; Keywords

[
  "as"
  "async"
  "await"
  "break"
  "case"
  "catch"
  "class"
  "const"
  "continue"
  "debugger"
  "default"
  "delete"
  "do"
  "else"
  "export"
  "extends"
  "finally"
  "for"
  "from"
  "function"
  "get"
  "if"
  "import"
  "in"
  "instanceof"
  "let"
  "new"
  "of"
  "return"
  "set"
  "static"
  "switch"
  "throw"
  "try"
  "typeof"
  "var"
  "while"
  "with"
  "yield"
] @keyword

(unary_expression
  "void" @keyword)

; Operators

[
  "!"
  "!="
  "!=="
  "%"
  "%="
  "&"
  "&&"
  "&&="
  "&="
  "*"
  "**"
  "**="
  "*="
  "+"
  "++"
  "+="
  "-"
  "--"
  "-="
  "..."
  "/"
  "/="
  "<"
  "<<"
  "<<="
  "<="
  "="
  "=="
  "==="
  "=>"
  ">"
  ">="
  ">>"
  ">>="
  ">>>"
  ">>>="
  "?"
  (optional_chain)
  "??"
  "??="
  "^"
  "^="
  "|"
  "|="
  "||"
  "||="
  "~"
] @operator

; Punctuation

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket

[
  ","
  "."
  ":"
  ";"
] @punctuation.delimiter

; Strings, template literals, escapes, regexes, and comments

[
  (string)
  (template_string)
] @string

(escape_sequence) @escape
(regex) @escape
(regex
  "/" @escape)

(template_substitution
  ["${" "}"] @punctuation.special)

; Decorators (override function/property captures on decorator targets)

(decorator
  "@" @attribute)
(decorator
  (identifier) @attribute)
(decorator
  (call_expression
    function: (identifier) @attribute))
(decorator
  (member_expression
    object: (identifier) @attribute
    property: (property_identifier) @attribute))
(decorator
  (member_expression
    property: (property_identifier) @attribute))
(decorator
  (call_expression
    function: (member_expression
      object: (identifier) @attribute
      property: (property_identifier) @attribute)))
(decorator
  (call_expression
    function: (member_expression
      property: (property_identifier) @attribute)))

(comment) @comment
(html_comment) @comment
(hash_bang_line) @comment
"#
    };
}

/// JavaScript-specific highlight extensions layered on top of `js_common_highlights_query!`.
macro_rules! js_extension_highlights_query {
    () => {
        r#"
; JavaScript class names, parameters, and class fields

(class_declaration
  name: (identifier) @type)
(class
  name: (identifier) @type)

(formal_parameters
  (identifier) @variable.parameter)
(formal_parameters
  (assignment_pattern
    left: (identifier) @variable.parameter))
(formal_parameters
  (rest_pattern
    (identifier) @variable.parameter))
(formal_parameters
  (object_pattern
    (shorthand_property_identifier_pattern) @variable.parameter))
(formal_parameters
  (object_pattern
    (pair_pattern
      value: (identifier) @variable.parameter)))
(formal_parameters
  (object_pattern
    (object_assignment_pattern
      left: (shorthand_property_identifier_pattern) @variable.parameter)))
(formal_parameters
  (object_pattern
    (rest_pattern
      (identifier) @variable.parameter)))
(formal_parameters
  (array_pattern
    (identifier) @variable.parameter))
(formal_parameters
  (array_pattern
    (assignment_pattern
      left: (identifier) @variable.parameter)))
(formal_parameters
  (array_pattern
    (rest_pattern
      (identifier) @variable.parameter)))

(field_definition
  property: [
    (property_identifier)
    (private_property_identifier)
  ] @function.method
  value: [
    (function_expression)
    (arrow_function)
    (generator_function)
  ])
"#
    };
}

/// TypeScript-specific highlight extensions layered on top of `js_common_highlights_query!`.
macro_rules! ts_extension_highlights_query {
    () => {
        r#"
; TypeScript types, enums, and parameters

(type_identifier) @type
(this_type) @variable.builtin

(enum_declaration
  name: (identifier) @type)
(enum_body
  name: (property_identifier) @constant)
(enum_assignment
  name: (property_identifier) @constant)

(required_parameter
  pattern: (identifier) @variable.parameter)
(required_parameter
  name: (identifier) @variable.parameter)
(required_parameter
  pattern: (rest_pattern
    (identifier) @variable.parameter))
(required_parameter
  name: (rest_pattern
    (identifier) @variable.parameter))
(required_parameter
  pattern: (object_pattern
    (shorthand_property_identifier_pattern) @variable.parameter))
(required_parameter
  pattern: (object_pattern
    (pair_pattern
      value: (identifier) @variable.parameter)))
(required_parameter
  pattern: (object_pattern
    (object_assignment_pattern
      left: (shorthand_property_identifier_pattern) @variable.parameter)))
(required_parameter
  pattern: (object_pattern
    (rest_pattern
      (identifier) @variable.parameter)))
(required_parameter
  pattern: (array_pattern
    (identifier) @variable.parameter))
(required_parameter
  pattern: (array_pattern
    (assignment_pattern
      left: (identifier) @variable.parameter)))
(required_parameter
  pattern: (array_pattern
    (rest_pattern
      (identifier) @variable.parameter)))
(optional_parameter
  pattern: (identifier) @variable.parameter)
(optional_parameter
  name: (identifier) @variable.parameter)
(optional_parameter
  pattern: (object_pattern
    (shorthand_property_identifier_pattern) @variable.parameter))
(optional_parameter
  pattern: (object_pattern
    (pair_pattern
      value: (identifier) @variable.parameter)))
(optional_parameter
  pattern: (object_pattern
    (object_assignment_pattern
      left: (shorthand_property_identifier_pattern) @variable.parameter)))
(optional_parameter
  pattern: (object_pattern
    (rest_pattern
      (identifier) @variable.parameter)))
(optional_parameter
  pattern: (array_pattern
    (identifier) @variable.parameter))
(optional_parameter
  pattern: (array_pattern
    (assignment_pattern
      left: (identifier) @variable.parameter)))
(optional_parameter
  pattern: (array_pattern
    (rest_pattern
      (identifier) @variable.parameter)))

; TypeScript signatures and class fields

(function_signature
  name: (identifier) @function)
(method_signature
  name: [
    (property_identifier)
    (private_property_identifier)
  ] @function.method)
(abstract_method_signature
  name: [
    (property_identifier)
    (private_property_identifier)
  ] @function.method)
(public_field_definition
  name: [
    (property_identifier)
    (private_property_identifier)
  ] @function.method
  value: [
    (function_expression)
    (arrow_function)
    (generator_function)
  ])

; TypeScript keywords & predefined types (predefined_type after "void" so `: void` is @type.builtin)

[
  "abstract"
  "accessor"
  "assert"
  "asserts"
  "declare"
  "enum"
  "global"
  "implements"
  "infer"
  "interface"
  "is"
  "keyof"
  "module"
  "namespace"
  "override"
  "private"
  "protected"
  "public"
  "readonly"
  "require"
  "satisfies"
  "type"
  "using"
] @keyword

(predefined_type) @type.builtin

; TypeScript punctuation & template literal types

"?:" @punctuation.delimiter

(type_arguments
  ["<" ">"] @punctuation.bracket)
(type_parameters
  ["<" ">"] @punctuation.bracket)

(template_literal_type) @string
(template_type
  ["${" "}"] @punctuation.special)
"#
    };
}

/// JSX/TSX markup highlight rules layered after base JS/TS queries so tag names,
/// React components, attributes, delimiters, and embedded expression braces win.
macro_rules! jsx_highlights_query {
    () => {
        r#"
; Intrinsic HTML tags

(jsx_opening_element
  name: (identifier) @tag)
(jsx_closing_element
  name: (identifier) @tag)
(jsx_self_closing_element
  name: (identifier) @tag)
(jsx_namespace_name
  (identifier) @tag)

; PascalCase React components & member-expression components (override @tag)

((jsx_opening_element
  name: (identifier) @constructor)
  (#match? @constructor "^[A-Z]"))
((jsx_closing_element
  name: (identifier) @constructor)
  (#match? @constructor "^[A-Z]"))
((jsx_self_closing_element
  name: (identifier) @constructor)
  (#match? @constructor "^[A-Z]"))

(jsx_opening_element
  name: (member_expression
    object: (identifier) @constructor
    property: (property_identifier) @constructor))
(jsx_opening_element
  name: (member_expression
    property: (property_identifier) @constructor))
(jsx_closing_element
  name: (member_expression
    object: (identifier) @constructor
    property: (property_identifier) @constructor))
(jsx_closing_element
  name: (member_expression
    property: (property_identifier) @constructor))
(jsx_self_closing_element
  name: (member_expression
    object: (identifier) @constructor
    property: (property_identifier) @constructor))
(jsx_self_closing_element
  name: (member_expression
    property: (property_identifier) @constructor))

; JSX attributes and character entities

(jsx_attribute
  (property_identifier) @tag.attribute)
(jsx_attribute
  (jsx_namespace_name
    (identifier) @tag.attribute))
(html_character_reference) @escape

; JSX tag and fragment delimiters (fragments use nameless opening/closing elements)

(jsx_opening_element
  ["<" ">"] @tag.delimiter)
(jsx_closing_element
  ["</" ">"] @tag.delimiter)
(jsx_self_closing_element
  ["<" "/>"] @tag.delimiter)

; JSX embedded expression braces

(jsx_expression
  ["{" "}"] @punctuation.special)
"#
    };
}

/// Self-contained JavaScript highlights query (`tree_sitter_javascript::LANGUAGE`).
const JAVASCRIPT_HIGHLIGHTS_QUERY: &str = concat!(
    js_common_highlights_query!(),
    js_extension_highlights_query!()
);

/// Self-contained JSX highlights query (`tree_sitter_javascript::LANGUAGE`).
const JSX_HIGHLIGHTS_QUERY: &str = concat!(
    js_common_highlights_query!(),
    js_extension_highlights_query!(),
    jsx_highlights_query!()
);

/// Self-contained TypeScript highlights query (`LANGUAGE_TYPESCRIPT`).
const TYPESCRIPT_HIGHLIGHTS_QUERY: &str = concat!(
    js_common_highlights_query!(),
    ts_extension_highlights_query!()
);

/// Self-contained TSX highlights query (`LANGUAGE_TSX`).
const TSX_HIGHLIGHTS_QUERY: &str = concat!(
    js_common_highlights_query!(),
    ts_extension_highlights_query!(),
    jsx_highlights_query!()
);

/// Supported programming languages for LSP and syntax-highlighting routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    C,
    Cpp,
    Go,
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Html,
    Css,
    Dotenv,
}

fn is_dotenv_filename(name: &str) -> bool {
    if name.eq_ignore_ascii_case(".env") {
        return true;
    }
    if name.len() > 5
        && name
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(".env."))
    {
        return true;
    }
    let Some(suffix_start) = name.len().checked_sub(4) else {
        return false;
    };
    suffix_start > 0
        && name
            .get(suffix_start..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".env"))
}

impl Language {
    /// Detects a supported language from a file path name or extension.
    #[must_use]
    pub fn from_path(path: impl AsRef<Path>) -> Option<Self> {
        let path = path.as_ref();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && is_dotenv_filename(name)
        {
            return Some(Self::Dotenv);
        }
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("rs") {
            Some(Self::Rust)
        } else if ext.eq_ignore_ascii_case("c") || ext.eq_ignore_ascii_case("h") {
            Some(Self::C)
        } else if ext.eq_ignore_ascii_case("cc")
            || ext.eq_ignore_ascii_case("cpp")
            || ext.eq_ignore_ascii_case("cxx")
            || ext.eq_ignore_ascii_case("hh")
            || ext.eq_ignore_ascii_case("hpp")
            || ext.eq_ignore_ascii_case("hxx")
        {
            Some(Self::Cpp)
        } else if ext.eq_ignore_ascii_case("go") {
            Some(Self::Go)
        } else if ext.eq_ignore_ascii_case("ts")
            || ext.eq_ignore_ascii_case("mts")
            || ext.eq_ignore_ascii_case("cts")
        {
            Some(Self::TypeScript)
        } else if ext.eq_ignore_ascii_case("tsx") {
            Some(Self::Tsx)
        } else if ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("mjs")
            || ext.eq_ignore_ascii_case("cjs")
        {
            Some(Self::JavaScript)
        } else if ext.eq_ignore_ascii_case("jsx") {
            Some(Self::Jsx)
        } else if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
            Some(Self::Html)
        } else if ext.eq_ignore_ascii_case("css") {
            Some(Self::Css)
        } else {
            None
        }
    }

    /// Parses a [`Language`] from its string identifier.
    ///
    /// Accepted identifiers include `"rust"`, `"c"`, `"cpp"`, `"go"`, `"typescript"`,
    /// `"typescriptreact"`, `"javascript"`, `"javascriptreact"`, `"html"`, `"css"`,
    /// and `"dotenv"` (with `"env"` accepted as an alias).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "rust" => Some(Self::Rust),
            "c" => Some(Self::C),
            "cpp" => Some(Self::Cpp),
            "go" => Some(Self::Go),
            "typescript" => Some(Self::TypeScript),
            "typescriptreact" => Some(Self::Tsx),
            "javascript" => Some(Self::JavaScript),
            "javascriptreact" => Some(Self::Jsx),
            "html" => Some(Self::Html),
            "css" => Some(Self::Css),
            "dotenv" | "env" => Some(Self::Dotenv),
            _ => None,
        }
    }

    /// Returns the LSP `languageId` string for this language, if it is backed by an LSP server.
    #[must_use]
    pub const fn lsp_id(self) -> Option<&'static str> {
        match self {
            Self::Rust => Some("rust"),
            Self::C => Some("c"),
            Self::Cpp => Some("cpp"),
            Self::Go => Some("go"),
            Self::TypeScript => Some("typescript"),
            Self::Tsx => Some("typescriptreact"),
            Self::JavaScript => Some("javascript"),
            Self::Jsx => Some("javascriptreact"),
            Self::Html | Self::Css | Self::Dotenv => None,
        }
    }

    /// Returns the default language server executable name for this language, if any.
    #[must_use]
    pub const fn server_command(self) -> Option<&'static str> {
        match self {
            Self::Rust => Some("rust-analyzer"),
            Self::C | Self::Cpp => Some("clangd"),
            Self::Go => Some("gopls"),
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Jsx => {
                Some("typescript-language-server")
            }
            Self::Html | Self::Css | Self::Dotenv => None,
        }
    }

    /// Returns `true` if this language is backed by a configured LSP server.
    #[must_use]
    pub const fn has_lsp(self) -> bool {
        self.server_command().is_some() && self.lsp_id().is_some()
    }

    /// Returns default command-line arguments for this language's server.
    #[must_use]
    pub const fn server_args(self) -> &'static [&'static str] {
        match self {
            Self::C | Self::Cpp => &["--function-arg-placeholders=0"],
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Jsx => &["--stdio"],
            Self::Rust | Self::Go | Self::Html | Self::Css | Self::Dotenv => &[],
        }
    }

    /// Returns the short uppercase status-line label for this language.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Rust => "RUST",
            Self::C => "C",
            Self::Cpp => "C++",
            Self::Go => "GO",
            Self::TypeScript => "TYPESCRIPT",
            Self::Tsx => "TSX",
            Self::JavaScript => "JAVASCRIPT",
            Self::Jsx => "JSX",
            Self::Html => "HTML",
            Self::Css => "CSS",
            Self::Dotenv => "ENV",
        }
    }

    /// Returns the status-line label for any file path, including non-LSP formats.
    #[must_use]
    pub fn display_label_for_path(path: impl AsRef<Path>) -> &'static str {
        if let Some(lang) = Self::from_path(path.as_ref()) {
            return lang.display_label();
        }
        let Some(ext) = path.as_ref().extension().and_then(|ext| ext.to_str()) else {
            return "PLAIN";
        };
        if ext.eq_ignore_ascii_case("toml") {
            "TOML"
        } else if ext.eq_ignore_ascii_case("md") {
            "MARKDOWN"
        } else if ext.eq_ignore_ascii_case("json") {
            "JSON"
        } else if ext.eq_ignore_ascii_case("py") {
            "PYTHON"
        } else if ext.eq_ignore_ascii_case("sh")
            || ext.eq_ignore_ascii_case("bash")
            || ext.eq_ignore_ascii_case("zsh")
        {
            "SHELL"
        } else if ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml") {
            "YAML"
        } else if ext.eq_ignore_ascii_case("txt") {
            "TEXT"
        } else {
            "PLAIN"
        }
    }

    /// Finds the workspace/project root directory containing `start_path`.
    #[must_use]
    pub fn find_project_root(self, start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
        match self {
            Self::Rust => find_rust_project_root(start_path, fs),
            Self::C | Self::Cpp => find_c_project_root(start_path, fs),
            Self::Go => find_go_project_root(start_path, fs),
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Jsx => {
                find_js_ts_project_root(start_path, fs)
            }
            Self::Html | Self::Css | Self::Dotenv => None,
        }
    }

    /// Returns the bundled tree-sitter grammar and highlights query, if available.
    #[must_use]
    pub fn tree_sitter_grammar(self) -> Option<(tree_sitter::Language, &'static str)> {
        match self {
            Self::Rust => Some((
                tree_sitter_rust::LANGUAGE.into(),
                tree_sitter_rust::HIGHLIGHTS_QUERY,
            )),
            Self::C => Some((
                tree_sitter_c::LANGUAGE.into(),
                tree_sitter_c::HIGHLIGHT_QUERY,
            )),
            Self::Go => Some((tree_sitter_go::LANGUAGE.into(), GO_HIGHLIGHTS_QUERY)),
            Self::TypeScript => Some((
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                TYPESCRIPT_HIGHLIGHTS_QUERY,
            )),
            Self::Tsx => Some((
                tree_sitter_typescript::LANGUAGE_TSX.into(),
                TSX_HIGHLIGHTS_QUERY,
            )),
            Self::JavaScript => Some((
                tree_sitter_javascript::LANGUAGE.into(),
                JAVASCRIPT_HIGHLIGHTS_QUERY,
            )),
            Self::Jsx => Some((
                tree_sitter_javascript::LANGUAGE.into(),
                JSX_HIGHLIGHTS_QUERY,
            )),
            Self::Html => Some((tree_sitter_html::LANGUAGE.into(), HTML_HIGHLIGHTS_QUERY)),
            Self::Css => Some((tree_sitter_css::LANGUAGE.into(), CSS_HIGHLIGHTS_QUERY)),
            // C++ has no bundled grammar; Dotenv uses a built-in lightweight scanner.
            Self::Cpp | Self::Dotenv => None,
        }
    }

    /// Returns tree-sitter node kinds considered comments or string literals.
    #[must_use]
    pub const fn comment_and_string_node_kinds(self) -> &'static [&'static str] {
        match self {
            Self::Rust => RUST_COMMENT_AND_STRING_KINDS,
            Self::C | Self::Cpp => C_COMMENT_AND_STRING_KINDS,
            Self::Go => GO_COMMENT_AND_STRING_KINDS,
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Jsx => {
                JS_TS_COMMENT_AND_STRING_KINDS
            }
            Self::Html => HTML_COMMENT_AND_STRING_KINDS,
            Self::Css => CSS_COMMENT_AND_STRING_KINDS,
            Self::Dotenv => &[],
        }
    }

    /// Returns tree-sitter node kinds that re-enter code inside a string literal
    /// (such as template literal `${...}` interpolations).
    #[must_use]
    pub(crate) const fn interpolation_node_kinds(self) -> &'static [&'static str] {
        match self {
            Self::TypeScript | Self::Tsx | Self::JavaScript | Self::Jsx => {
                JS_TS_INTERPOLATION_KINDS
            }
            Self::Rust | Self::C | Self::Cpp | Self::Go | Self::Html | Self::Css | Self::Dotenv => {
                &[]
            }
        }
    }
}

fn is_workspace_table_header(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with('#') {
        return false;
    }
    let trimmed = trimmed.split('#').next().unwrap_or("").trim();
    trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|table| table.trim() == "workspace")
}

fn project_search_start(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let absolute_start = if start_path.is_absolute() {
        start_path.to_path_buf()
    } else {
        fs.current_dir()
            .ok()
            .map(|cwd| cwd.join(start_path))
            .unwrap_or_else(|| start_path.to_path_buf())
    };
    let resolved = fs.canonicalize(&absolute_start).unwrap_or(absolute_start);
    if fs.is_file(&resolved) || (!fs.exists(&resolved) && resolved.extension().is_some()) {
        let parent = resolved.parent()?;
        if parent.as_os_str().is_empty() {
            Some(PathBuf::from("."))
        } else {
            Some(parent.to_path_buf())
        }
    } else if resolved.as_os_str().is_empty() {
        Some(PathBuf::from("."))
    } else {
        Some(resolved)
    }
}

/// Error returned when parsing a [`Language`] from an unrecognized identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseLanguageError(String);

impl std::fmt::Display for ParseLanguageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown language identifier '{}'", self.0)
    }
}

impl std::error::Error for ParseLanguageError {}

impl std::str::FromStr for Language {
    type Err = ParseLanguageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_id(s).ok_or_else(|| ParseLanguageError(s.to_owned()))
    }
}

/// Finds the enclosing Cargo workspace root or nearest `Cargo.toml` directory.
#[must_use]
pub fn find_rust_project_root(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let start = project_search_start(start_path, fs)?;
    let mut found_manifest_dir: Option<PathBuf> = None;
    let mut manifest_path = PathBuf::new();

    for current in start.ancestors() {
        if current.as_os_str().is_empty() {
            break;
        }
        manifest_path.clear();
        manifest_path.push(current);
        manifest_path.push("Cargo.toml");
        if fs.is_file(&manifest_path) {
            if found_manifest_dir.is_none() {
                found_manifest_dir = Some(current.to_path_buf());
            }

            if let Ok(contents) = fs.read_to_string(&manifest_path)
                && contents.lines().any(is_workspace_table_header)
            {
                return Some(current.to_path_buf());
            }
        }
    }

    found_manifest_dir
}

/// Finds the enclosing C/C++ project root directory using common build markers.
#[must_use]
pub fn find_c_project_root(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let start = project_search_start(start_path, fs)?;
    let mut candidate = PathBuf::new();
    for current in start.ancestors() {
        if current.as_os_str().is_empty() {
            break;
        }
        candidate.clear();
        candidate.push(current);
        if C_PROJECT_MARKERS.iter().any(|marker| {
            candidate.push(marker);
            let found = if *marker == ".git" {
                fs.exists(&candidate)
            } else {
                fs.is_file(&candidate)
            };
            candidate.pop();
            found
        }) {
            return Some(current.to_path_buf());
        }
    }
    None
}

/// Finds the enclosing Go workspace (`go.work`), module (`go.mod`), or `.git` root directory.
#[must_use]
pub fn find_go_project_root(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let start = project_search_start(start_path, fs)?;
    let mut found_mod_dir: Option<PathBuf> = None;
    let mut found_git_dir: Option<PathBuf> = None;
    let mut candidate = PathBuf::new();

    for current in start.ancestors() {
        if current.as_os_str().is_empty() {
            break;
        }
        candidate.clear();
        candidate.push(current);

        candidate.push("go.work");
        if fs.is_file(&candidate) {
            return Some(current.to_path_buf());
        }
        candidate.pop();

        if found_mod_dir.is_none() {
            candidate.push("go.mod");
            if fs.is_file(&candidate) {
                found_mod_dir = Some(current.to_path_buf());
            }
            candidate.pop();
        }

        if found_git_dir.is_none() {
            candidate.push(".git");
            if fs.exists(&candidate) {
                found_git_dir = Some(current.to_path_buf());
            }
            candidate.pop();
        }
    }

    found_mod_dir.or(found_git_dir)
}

/// Finds the enclosing JS/TS project root (`tsconfig.json`, `jsconfig.json`, `package.json`, or `.git`).
#[must_use]
pub fn find_js_ts_project_root(start_path: &Path, fs: &dyn WorkspaceFs) -> Option<PathBuf> {
    let start = project_search_start(start_path, fs)?;
    let mut found_git_dir: Option<PathBuf> = None;
    let mut candidate = PathBuf::new();

    for current in start.ancestors() {
        if current.as_os_str().is_empty() {
            break;
        }
        candidate.clear();
        candidate.push(current);

        if JS_TS_PROJECT_MARKERS.iter().any(|marker| {
            candidate.push(marker);
            let found = fs.is_file(&candidate);
            candidate.pop();
            found
        }) {
            return Some(current.to_path_buf());
        }

        if found_git_dir.is_none() {
            candidate.push(".git");
            if fs.exists(&candidate) {
                found_git_dir = Some(current.to_path_buf());
            }
            candidate.pop();
        }
    }

    found_git_dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::MemoryFs;

    #[test]
    fn language_from_path_and_display_label() {
        assert_eq!(Language::from_path("main.c"), Some(Language::C));
        assert_eq!(Language::from_path("include/header.h"), Some(Language::C));
        assert_eq!(Language::from_path("MAIN.C"), Some(Language::C));
        assert_eq!(Language::from_path("src/main.cpp"), Some(Language::Cpp));
        assert_eq!(Language::from_path("src/main.cxx"), Some(Language::Cpp));
        assert_eq!(Language::from_path("src/main.hh"), Some(Language::Cpp));
        assert_eq!(Language::from_path("src/main.hxx"), Some(Language::Cpp));
        assert_eq!(Language::from_path("src/main.rs"), Some(Language::Rust));
        assert_eq!(Language::from_path("cmd/main.go"), Some(Language::Go));
        assert_eq!(Language::from_path("MAIN.GO"), Some(Language::Go));
        assert_eq!(
            Language::from_path("src/app.ts"),
            Some(Language::TypeScript)
        );
        assert_eq!(
            Language::from_path("src/mod.mts"),
            Some(Language::TypeScript)
        );
        assert_eq!(
            Language::from_path("src/mod.cts"),
            Some(Language::TypeScript)
        );
        assert_eq!(
            Language::from_path("SRC/APP.TS"),
            Some(Language::TypeScript)
        );
        assert_eq!(
            Language::from_path("SRC/MOD.MTS"),
            Some(Language::TypeScript)
        );
        assert_eq!(
            Language::from_path("SRC/MOD.CTS"),
            Some(Language::TypeScript)
        );
        assert_eq!(Language::from_path("src/App.tsx"), Some(Language::Tsx));
        assert_eq!(Language::from_path("SRC/APP.TSX"), Some(Language::Tsx));
        assert_eq!(
            Language::from_path("src/index.js"),
            Some(Language::JavaScript)
        );
        assert_eq!(
            Language::from_path("src/mod.mjs"),
            Some(Language::JavaScript)
        );
        assert_eq!(
            Language::from_path("src/mod.cjs"),
            Some(Language::JavaScript)
        );
        assert_eq!(
            Language::from_path("SRC/INDEX.JS"),
            Some(Language::JavaScript)
        );
        assert_eq!(
            Language::from_path("SRC/MOD.MJS"),
            Some(Language::JavaScript)
        );
        assert_eq!(
            Language::from_path("SRC/MOD.CJS"),
            Some(Language::JavaScript)
        );
        assert_eq!(Language::from_path("src/App.jsx"), Some(Language::Jsx));
        assert_eq!(Language::from_path("SRC/APP.JSX"), Some(Language::Jsx));
        assert_eq!(Language::from_path("index.html"), Some(Language::Html));
        assert_eq!(Language::from_path("legacy/page.htm"), Some(Language::Html));
        assert_eq!(Language::from_path("INDEX.HTML"), Some(Language::Html));
        assert_eq!(Language::from_path("PAGE.HTM"), Some(Language::Html));
        assert_eq!(Language::from_path("styles/app.css"), Some(Language::Css));
        assert_eq!(Language::from_path("APP.CSS"), Some(Language::Css));
        assert_eq!(Language::from_path("notes.txt"), None);

        assert_eq!(Language::display_label_for_path("src/main.cxx"), "C++");
        assert_eq!(Language::display_label_for_path("src/main.hh"), "C++");
        assert_eq!(Language::display_label_for_path("src/main.hxx"), "C++");
        assert_eq!(Language::display_label_for_path("src/main.rs"), "RUST");
        assert_eq!(Language::display_label_for_path("cmd/main.go"), "GO");
        assert_eq!(Language::display_label_for_path("src/app.ts"), "TYPESCRIPT");
        assert_eq!(
            Language::display_label_for_path("src/mod.mts"),
            "TYPESCRIPT"
        );
        assert_eq!(
            Language::display_label_for_path("src/mod.cts"),
            "TYPESCRIPT"
        );
        assert_eq!(Language::display_label_for_path("src/App.tsx"), "TSX");
        assert_eq!(
            Language::display_label_for_path("src/index.js"),
            "JAVASCRIPT"
        );
        assert_eq!(
            Language::display_label_for_path("src/mod.mjs"),
            "JAVASCRIPT"
        );
        assert_eq!(
            Language::display_label_for_path("src/mod.cjs"),
            "JAVASCRIPT"
        );
        assert_eq!(Language::display_label_for_path("src/App.jsx"), "JSX");
        assert_eq!(Language::display_label_for_path("index.html"), "HTML");
        assert_eq!(Language::display_label_for_path("page.htm"), "HTML");
        assert_eq!(Language::display_label_for_path("styles/app.css"), "CSS");
        assert_eq!(Language::display_label_for_path("Cargo.toml"), "TOML");
        assert_eq!(Language::display_label_for_path("README.md"), "MARKDOWN");
        assert_eq!(Language::display_label_for_path("data.bin"), "PLAIN");
    }

    #[test]
    fn language_round_trips_id_and_server_command() {
        for (id, expected_lang, expected_cmd) in [
            ("rust", Language::Rust, "rust-analyzer"),
            ("c", Language::C, "clangd"),
            ("cpp", Language::Cpp, "clangd"),
            ("go", Language::Go, "gopls"),
            (
                "typescript",
                Language::TypeScript,
                "typescript-language-server",
            ),
            (
                "typescriptreact",
                Language::Tsx,
                "typescript-language-server",
            ),
            (
                "javascript",
                Language::JavaScript,
                "typescript-language-server",
            ),
            (
                "javascriptreact",
                Language::Jsx,
                "typescript-language-server",
            ),
        ] {
            let lang = Language::from_id(id).expect("known language id");
            assert_eq!(lang, expected_lang, "id {id:?}");
            assert!(lang.has_lsp(), "has_lsp for {lang:?}");
            assert_eq!(lang.lsp_id(), Some(id), "lsp_id for {lang:?}");
            assert_eq!(
                lang.server_command(),
                Some(expected_cmd),
                "server for {lang:?}"
            );
        }
        assert_eq!(Language::from_id("html"), Some(Language::Html));
        assert_eq!(Language::from_id("css"), Some(Language::Css));
        assert_eq!(Language::from_id("dotenv"), Some(Language::Dotenv));
        assert_eq!(Language::from_id("env"), Some(Language::Dotenv));
        assert_eq!(Language::from_id("python"), None);
        assert_eq!(Language::from_id(""), None);
        assert_eq!(Language::Rust.server_args(), &[] as &[&str]);
        assert_eq!(Language::Go.server_args(), &[] as &[&str]);
        assert_eq!(Language::TypeScript.server_args(), &["--stdio"]);
        assert_eq!(Language::Tsx.server_args(), &["--stdio"]);
        assert_eq!(Language::JavaScript.server_args(), &["--stdio"]);
        assert_eq!(Language::Jsx.server_args(), &["--stdio"]);
        assert_eq!(Language::Html.server_args(), &[] as &[&str]);
        assert_eq!(Language::Css.server_args(), &[] as &[&str]);
        assert_eq!(Language::Dotenv.server_args(), &[] as &[&str]);
        assert_eq!(
            Language::C.server_args(),
            &["--function-arg-placeholders=0"]
        );
        assert_eq!(
            Language::Cpp.server_args(),
            &["--function-arg-placeholders=0"]
        );
    }

    #[test]
    fn dotenv_filename_detection_and_negative_cases() {
        for path in [
            ".env",
            ".ENV",
            "config/.env",
            ".env.local",
            ".env.production",
            ".env.example",
            ".ENV.LOCAL",
            "deploy/.env.staging",
            "prod.env",
            "config/staging.ENV",
            "日本語.env",
            ".env.日本語",
        ] {
            assert_eq!(
                Language::from_path(path),
                Some(Language::Dotenv),
                "expected Dotenv for {path:?}"
            );
            assert_eq!(
                Language::display_label_for_path(path),
                "ENV",
                "expected ENV label for {path:?}"
            );
        }

        for path in [
            ".envrc",
            ".environment",
            ".env.",
            ".gitignore",
            "env",
            "myenv",
            "notes.txt",
            "foo.env.txt",
            "日.e",
        ] {
            assert_ne!(
                Language::from_path(path),
                Some(Language::Dotenv),
                "unexpected Dotenv detection for {path:?}"
            );
        }
    }

    #[test]
    fn syntax_only_languages_have_no_lsp_metadata_or_project_root() {
        let fs = MemoryFs::with_cwd("/ws");
        fs.add_file("/ws/Cargo.toml", "[package]\nname = \"ws\"\n");
        fs.add_file("/ws/index.html", "<!DOCTYPE html>\n");
        fs.add_file("/ws/page.htm", "<p>hi</p>\n");
        fs.add_file("/ws/app.css", "body { color: red; }\n");
        fs.add_file("/ws/.env", "PORT=8080\n");
        fs.add_file("/ws/.env.local", "DEBUG=true\n");

        for (lang, label, path) in [
            (Language::Html, "HTML", "/ws/index.html"),
            (Language::Html, "HTML", "/ws/page.htm"),
            (Language::Css, "CSS", "/ws/app.css"),
            (Language::Dotenv, "ENV", "/ws/.env"),
            (Language::Dotenv, "ENV", "/ws/.env.local"),
        ] {
            assert_eq!(Language::from_path(path), Some(lang));
            assert_eq!(lang.display_label(), label);
            assert!(!lang.has_lsp());
            assert_eq!(lang.lsp_id(), None);
            assert_eq!(lang.server_command(), None);
            assert_eq!(lang.server_args(), &[] as &[&str]);
            assert_eq!(lang.find_project_root(Path::new(path), &fs), None);
        }
        assert_eq!(
            Language::Dotenv.comment_and_string_node_kinds(),
            &[] as &[&str]
        );
    }

    #[test]
    fn tree_sitter_grammar_covers_supported_grammars() {
        assert!(Language::Rust.tree_sitter_grammar().is_some());
        assert!(Language::C.tree_sitter_grammar().is_some());
        assert!(Language::Go.tree_sitter_grammar().is_some());
        assert!(Language::TypeScript.tree_sitter_grammar().is_some());
        assert!(Language::Tsx.tree_sitter_grammar().is_some());
        assert!(Language::JavaScript.tree_sitter_grammar().is_some());
        assert!(Language::Jsx.tree_sitter_grammar().is_some());
        assert!(Language::Html.tree_sitter_grammar().is_some());
        assert!(Language::Css.tree_sitter_grammar().is_some());
        assert!(Language::Cpp.tree_sitter_grammar().is_none());
        assert!(Language::Dotenv.tree_sitter_grammar().is_none());
    }

    #[test]
    fn workspace_header_matching_rejects_comments_and_strings() {
        assert!(is_workspace_table_header("[workspace]"));
        assert!(is_workspace_table_header("  [workspace] # root"));
        assert!(is_workspace_table_header("[ workspace ]"));
        assert!(!is_workspace_table_header("# [workspace]"));
        assert!(!is_workspace_table_header("name = \"[workspace]\""));
        assert!(!is_workspace_table_header("[workspace.package]"));
    }

    #[test]
    fn find_rust_project_root_prefers_workspace_over_member_crate() {
        let fs = MemoryFs::with_cwd("/ws");
        fs.add_file(
            "/ws/Cargo.toml",
            "[workspace]\nmembers = [\"crates/app\"]\n",
        );
        fs.add_file("/ws/crates/app/Cargo.toml", "[package]\nname = \"app\"\n");
        fs.add_file("/ws/crates/app/src/main.rs", "fn main() {}\n");

        let root = Language::Rust
            .find_project_root(Path::new("/ws/crates/app/src/main.rs"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/ws"));
    }

    #[test]
    fn find_rust_project_root_handles_single_crate_nested_file() {
        let fs = MemoryFs::with_cwd("/demo");
        fs.add_file("/demo/Cargo.toml", "[package]\nname = \"demo\"\n");
        fs.add_file("/demo/src/lib.rs", "");

        let root = Language::Rust
            .find_project_root(Path::new("src/lib.rs"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/demo"));
    }

    #[test]
    fn find_c_project_root_finds_build_markers_and_ignores_unrelated_files() {
        let fs = MemoryFs::with_cwd("/c_proj");
        fs.add_file("/c_proj/CMakeLists.txt", "project(demo C)\n");
        fs.add_file("/c_proj/src/nested/main.c", "");

        let root = Language::C
            .find_project_root(Path::new("/c_proj/src/nested/main.c"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/c_proj"));
    }

    #[test]
    fn find_c_project_root_ignores_makefile_directory_and_accepts_git_dir() {
        let fs = MemoryFs::with_cwd("/c_git");
        fs.add_dir("/c_git/.git");
        fs.add_dir("/c_git/sub/Makefile");
        fs.add_file("/c_git/sub/main.c", "");

        let root = Language::C
            .find_project_root(Path::new("/c_git/sub/main.c"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/c_git"));
    }

    #[test]
    fn find_go_project_root_prefers_go_work_over_go_mod_and_git() {
        let fs = MemoryFs::with_cwd("/repo");
        fs.add_dir("/repo/.git");
        fs.add_file("/repo/go.work", "go 1.24\nuse ./svc\n");
        fs.add_file("/repo/svc/go.mod", "module example.com/svc\n");
        fs.add_file("/repo/svc/cmd/main.go", "package main\n");

        let root = Language::Go
            .find_project_root(Path::new("/repo/svc/cmd/main.go"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/repo"));
    }

    #[test]
    fn find_go_project_root_prefers_go_mod_over_outer_git_repo() {
        let fs = MemoryFs::with_cwd("/mono");
        fs.add_dir("/mono/.git");
        fs.add_file("/mono/services/api/go.mod", "module example.com/api\n");
        fs.add_file(
            "/mono/services/api/internal/server.go",
            "package internal\n",
        );

        let root = Language::Go
            .find_project_root(Path::new("services/api/internal/server.go"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/mono/services/api"));
    }

    #[test]
    fn find_go_project_root_ignores_marker_directories_and_falls_back_to_git() {
        let fs = MemoryFs::with_cwd("/go_git");
        fs.add_dir("/go_git/.git");
        fs.add_dir("/go_git/sub/go.work");
        fs.add_dir("/go_git/sub/go.mod");
        fs.add_file("/go_git/sub/main.go", "package main\n");

        let root = Language::Go
            .find_project_root(Path::new("/go_git/sub/main.go"), &fs)
            .unwrap();
        assert_eq!(root, PathBuf::from("/go_git"));
    }

    #[test]
    fn find_go_project_root_returns_none_without_markers() {
        let fs = MemoryFs::with_cwd("/scratch");
        fs.add_file("/scratch/main.go", "package main\n");

        assert_eq!(
            Language::Go.find_project_root(Path::new("/scratch/main.go"), &fs),
            None
        );
    }

    #[test]
    fn find_js_ts_project_root_prefers_nearest_config_or_package_over_outer_git() {
        for marker in ["tsconfig.json", "jsconfig.json", "package.json"] {
            let fs = MemoryFs::with_cwd("/mono");
            fs.add_dir("/mono/.git");
            fs.add_file(format!("/mono/packages/web/{marker}"), "{}\n");
            fs.add_file("/mono/packages/web/src/index.ts", "export const x = 1;\n");
            fs.add_file(
                "/mono/packages/web/src/App.tsx",
                "export const App = () => <div />;\n",
            );
            fs.add_file("/mono/packages/web/src/util.js", "export const y = 2;\n");
            fs.add_file(
                "/mono/packages/web/src/Widget.jsx",
                "export const Widget = () => <span />;\n",
            );

            assert_eq!(
                Language::TypeScript.find_project_root(Path::new("packages/web/src/index.ts"), &fs),
                Some(PathBuf::from("/mono/packages/web")),
                "marker {marker} for TypeScript"
            );
            assert_eq!(
                Language::Tsx.find_project_root(Path::new("/mono/packages/web/src/App.tsx"), &fs),
                Some(PathBuf::from("/mono/packages/web")),
                "marker {marker} for Tsx"
            );
            assert_eq!(
                Language::JavaScript.find_project_root(Path::new("packages/web/src/util.js"), &fs),
                Some(PathBuf::from("/mono/packages/web")),
                "marker {marker} for JavaScript"
            );
            assert_eq!(
                Language::Jsx
                    .find_project_root(Path::new("/mono/packages/web/src/Widget.jsx"), &fs),
                Some(PathBuf::from("/mono/packages/web")),
                "marker {marker} for Jsx"
            );
        }
    }

    #[test]
    fn find_js_ts_project_root_ignores_marker_directories_and_falls_back_to_git() {
        let fs = MemoryFs::with_cwd("/ts_git");
        fs.add_dir("/ts_git/.git");
        fs.add_dir("/ts_git/sub/tsconfig.json");
        fs.add_dir("/ts_git/sub/jsconfig.json");
        fs.add_dir("/ts_git/sub/package.json");
        fs.add_file("/ts_git/sub/main.ts", "export const ok = true;\n");

        assert_eq!(
            find_js_ts_project_root(Path::new("/ts_git/sub/main.ts"), &fs),
            Some(PathBuf::from("/ts_git"))
        );
    }

    #[test]
    fn find_js_ts_project_root_returns_none_without_markers() {
        let fs = MemoryFs::with_cwd("/scratch");
        fs.add_file("/scratch/index.ts", "export const x = 1;\n");
        fs.add_file("/scratch/App.tsx", "export const App = () => <div />;\n");
        fs.add_file("/scratch/index.js", "export const y = 2;\n");
        fs.add_file("/scratch/App.jsx", "export const App = () => <div />;\n");

        assert_eq!(
            Language::TypeScript.find_project_root(Path::new("/scratch/index.ts"), &fs),
            None
        );
        assert_eq!(
            Language::Tsx.find_project_root(Path::new("/scratch/App.tsx"), &fs),
            None
        );
        assert_eq!(
            Language::JavaScript.find_project_root(Path::new("/scratch/index.js"), &fs),
            None
        );
        assert_eq!(
            Language::Jsx.find_project_root(Path::new("/scratch/App.jsx"), &fs),
            None
        );
    }
}
