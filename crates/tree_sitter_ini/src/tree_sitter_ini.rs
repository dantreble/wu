//! A Tree-sitter grammar for INI files, including Unreal Engine's config syntax.

use tree_sitter_language::LanguageFn;

unsafe extern "C" {
    fn tree_sitter_ini() -> *const ();
}

pub const LANGUAGE: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_ini) };
