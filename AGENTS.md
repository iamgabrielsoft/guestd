# AGENTS.md

- Keep `unsafe` blocks small and add a `// SAFETY:` comment explaining the invariant.
- Every Rust source file must start with a short module-level description using `//!`.
- Avoid `unwrap()` in production code; it is acceptable in tests.
- Comment why code does something when the reason is not obvious from names or types.
- Add explicit, thorough comments around protocol definitions, wire formats, Linux/syscall assumptions, computer networking, and other code that depends on deep systems' knowledge.
- This project is primarily developed for Linux; do not add Windows or other OS portability paths unless explicitly requested.
- Use `thiserror` for custom errors, but keep explicit error types in public function signatures instead of hiding them behind `Result<T>` aliases.
- Public Rust APIs that are expected to be called across modules should use Rustdoc `///` comments.
- Do not optimize for beautiful code over debuggable code. Write code that can be understood during an outage.
- Fallible public APIs should return module or operation-specific error types using `thiserror` instead of generic `io::Error`, unless the function is a private helper or direct OS wrapper.
