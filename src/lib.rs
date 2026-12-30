//! `tuixt` is a terminal text editor library and application built on `ratatui`
//! and `crossterm`, featuring a piece-tree buffer, tree-sitter syntax
//! highlighting, file explorer, tabbed editing, and LSP integration.

pub mod app;
pub mod buffer;
pub mod clipboard;
pub mod fs;
pub mod git;
pub mod language;
pub mod lsp;
pub mod piece_tree;
pub mod render;
pub mod scheduler;
pub mod surface;
pub mod syntax;
pub mod text;
pub mod theme;
pub mod view;
