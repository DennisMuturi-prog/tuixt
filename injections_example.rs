
use std::collections::HashMap;

// 1. COMPLEX CODE INSIDE MACROS (Self-injection: Rust inside Rust)
// Without injections.scm, `tree-sitter-rust` only sees a flat `token_tree` here.
// Notice how `let`, `fn`, `Vec`, and `async` inside these macros lose their proper keyword/type coloring:
macro_rules! generate_service {
    ($name:ident) => {
        pub struct $name {
            cache: HashMap<String, Vec<u8>>,
        }

        impl $name {
            pub async fn fetch(&self, id: u64) -> Option<String> {
                let mut result = String::new();
                if id > 0 {
                    result.push_str("ok");
                }
                Some(result)
            }
        }
    };
}

fn macro_call_with_complex_rust() {
    // Everything inside `tokio::select!` or `cfg_if!` is an unparsed token tree without injections:
    let _ = dbg!({
        let items: Vec<i32> = (0..10).filter(|x| x % 2 == 0).collect();
        items.len()
    });
}

// 2. DOC COMMENTS WITH MARKDOWN & CODE BLOCKS (Markdown injection)
// Without injections.scm, the entire block below is colored as one flat `@comment` color.
// With injections.scm, the heading, bold text, and inner Rust code block get full syntax highlighting:
/// # Usage Example
///
/// This function does **important** work. Here is how you call it:
///
/// ```rust
/// let x: Vec<i32> = vec![1, 2, 3];
/// assert_eq!(x.len(), 3);
/// ```
pub fn documented_function() {}

// 3. REGEX STRINGS (Regex injection)
// Without injections.scm, the pattern is one solid string color.
// With injections.scm, `\d+`, `[a-z]`, `{2,4}`, and `(?P<name>...)` are highlighted as regex tokens:
pub fn parse_regex() {
    let re = regex::Regex::new(r"^(?P<user>[a-zA-Z0-9._%+-]+)@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,4}$").unwrap();
}

// 4. SQL QUERIES IN MACROS OR STRINGS (SQL injection)
// Without injections.scm, `SELECT`, `FROM`, `WHERE`, and `JOIN` are plain string text:
pub fn run_query() {
    let query = r#"
        SELECT u.id, u.email, COUNT(o.id) AS order_count
        FROM users u
        LEFT JOIN orders o ON o.user_id = u.id
        WHERE u.active = true AND u.created_at > '2025-01-01'
        GROUP BY u.id
    "#;
}