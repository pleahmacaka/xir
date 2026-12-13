//! Diagnostics: one line per item, `file:line:col CODE message`.
//! Items with the same code and message are grouped onto one line.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub line: u32,
    pub col: u32,
}

#[derive(Clone, Debug)]
pub struct Diag {
    pub span: Span,
    pub code: &'static str,
    pub msg: String,
}

#[derive(Default)]
pub struct Diags {
    pub items: Vec<Diag>,
}

impl Diags {
    pub fn err(&mut self, span: Span, code: &'static str, msg: impl Into<String>) {
        self.items.push(Diag {
            span,
            code,
            msg: msg.into(),
        });
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    /// Render grouped, sorted by first occurrence position.
    pub fn render(&self, file: &str) -> String {
        let mut groups: Vec<(&Diag, Vec<Span>)> = Vec::new();
        for d in &self.items {
            match groups
                .iter_mut()
                .find(|(g, _)| g.code == d.code && g.msg == d.msg)
            {
                Some((_, more)) => more.push(d.span),
                None => groups.push((d, Vec::new())),
            }
        }
        groups.sort_by_key(|(d, _)| (d.span.line, d.span.col));
        let mut out = String::new();
        for (d, more) in groups {
            out.push_str(&format!(
                "{}:{}:{} {} {}",
                file, d.span.line, d.span.col, d.code, d.msg
            ));
            if !more.is_empty() {
                let at: Vec<String> = more
                    .iter()
                    .map(|s| format!("{}:{}", s.line, s.col))
                    .collect();
                out.push_str(&format!(" (+{} more at {})", more.len(), at.join(" ")));
            }
            out.push('\n');
        }
        out
    }
}

/// A single-item error not tied to a source position (artifact, target, IO).
pub fn line(file: &str, code: &str, msg: &str) -> String {
    format!("{file}:1:1 {code} {msg}")
}

/// Long-form explanations for `xir --explain CODE`.
/// Every diagnostic code, in order. `xir help codes` lists them; a test checks
/// that each has an explanation and that the sources use no other code.
pub const CODES: &[&str] = &[
    "E0001", "E0002", "E0003", "E0101", "E0102", "E0103", "E0104", "E0105", "E0201", "E0202",
    "E0203", "E0204", "E0205", "E0206", "E0207", "E0208", "E0209", "E0210", "E0211", "E0212",
    "E0213", "E0214", "E0215", "E0216", "E0217", "E0218", "E0219", "E0220", "E0221", "E0222",
    "E0223", "E0224", "E0225", "E0301", "E0302", "E0303", "E0304", "E0305", "E0306", "E0401",
    "E0402", "E0403", "E0404", "E0501", "E0601", "E0602", "E0701", "E0801", "E0901", "E0902",
    "E0903", "R0001", "R0002", "R0003", "R0004", "R0005", "R0006", "R0007", "R0008", "R0009",
    "R0010",
];

pub fn explain(code: &str) -> Option<&'static str> {
    Some(match code {
        "E0001" => {
            "A character that is not part of Xir syntax. Allowed: ASCII identifiers, numbers, operators, braces, `//` comments."
        }
        "E0002" => {
            "Malformed number literal. Forms: 123, 0x7f, 0b1010, 1_000, 1.5, 2e10, with optional type suffix (10u8, 1.0f32)."
        }
        "E0003" => {
            "Malformed string literal: unterminated, or an unknown escape. Escapes: \\n \\t \\r \\0 \\\\ \\\" \\xHH."
        }
        "E0101" => {
            "The parser expected a specific token. Statements end at a newline or `;`. `else` must be on the same line as the closing `}` of the `if` block."
        }
        "E0102" => "An expression was expected here.",
        "E0103" => {
            "A type was expected. Types: i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 bool [T; N] str buf[T] res[T] task[T]."
        }
        "E0104" => "Only a variable or an array element (`a[i]`, `a[i][j]`) can be assigned.",
        "E0105" => "Top level allows only `use name`, `fn`, `sync fn` and `ext fn` items.",
        "E0201" => {
            "The variable is not in scope. Variables are block scoped and must be declared with `let` before use."
        }
        "E0202" => "No `fn` or `ext fn` with this name exists in the module.",
        "E0203" => "Two items share one name. Function names are unique across `fn` and `ext fn`.",
        "E0204" => {
            "The types do not match. Xir has no implicit conversions; use `as` (checked) to convert."
        }
        "E0205" => "The call passes a different number of arguments than the function declares.",
        "E0206" => {
            "The operator is not defined for this type. Arithmetic: ints and floats. Bit ops: ints and bool. `&&` `||` `!`: bool. Unary `-`: signed ints and floats."
        }
        "E0207" => "Names starting with `xir_` are reserved for the runtime.",
        "E0208" => {
            "The variable was declared without `mut`. Declare it as `let mut name = ...` to assign to it."
        }
        "E0209" => {
            "This `as` conversion is not allowed. Allowed: int<->int (checked at runtime when the value may not fit), int<->float (float->int checked), float<->float, bool->int."
        }
        "E0210" => "The literal does not fit in its type.",
        "E0211" => "`break` and `continue` are only valid inside `while`.",
        "E0212" => {
            "A function with a return type can reach its end without `ret`. Every path must end in `ret value`."
        }
        "E0213" => {
            "`ret` does not match the function: unit functions use `ret`, others use `ret value`."
        }
        "E0214" => {
            "An expression statement must be a call. A computed value that is never used is rejected."
        }
        "E0215" => {
            "The type is not allowed here. Arrays live in local variables (pass data as buf[T]); buf elements are scalars; `ext fn` takes and returns scalars only."
        }
        "E0216" => "Indexing `x[i]` needs an array, buf[T] or str.",
        "E0217" => "The indexed value must be a variable or an element of one.",
        "E0218" => "The array literal length does not match the declared array type.",
        "E0219" => {
            "`main` must be `fn main()` or `fn main() -> i32`. Its i32 result becomes the process exit code."
        }
        "E0220" => "`xir run` needs a `main` function.",
        "E0221" => "A constant index is outside the array. Valid indices are 0..length-1.",
        "E0222" => {
            "`str` values (string literals) are immutable. Copy into a buf[u8] with buf(len(s), 0u8) and copy(dst, src) to modify."
        }
        "E0223" => {
            "`?` returns the error from the current function, so the function must return res[T]."
        }
        "E0224" => {
            "`fail(code)` needs a known res[T] type: use it as a return value, an argument, or a `let` with a declared type."
        }
        "E0225" => {
            "`spawn` starts a Xir function as a child task. Builtins and `ext fn` cannot be spawned; wrap them in a Xir function."
        }
        "E0301" => {
            "Unsupported target triple. Supported: x86_64 and aarch64 on Linux (e.g. x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu), or `host`."
        }
        "E0302" => {
            "The CPU name is not known to this LLVM for the target architecture. Names come from LLVM's CPU table (scripts/gen-cpus.sh)."
        }
        "E0303" => {
            "The artifact was built for a different target than the destination. Triple arch, OS and environment must match; the CPU must be the destination CPU or a baseline level (x86-64-v2/v3/v4, generic) whose features the destination has; every +feature in the artifact must be present on the destination."
        }
        "E0304" => {
            "Every build names its target: pass `--target <triple|host>`, and `--cpu <name>` unless the target is `host`."
        }
        "E0305" => {
            "Feature strings are comma separated `+name` or `-name` items, e.g. `+avx2,-avx512f`."
        }
        "E0306" => "fs allow-list entries must be absolute paths.",
        "E0401" => "The file is not an exb artifact, or its header is damaged.",
        "E0402" => {
            "The LLVM verifier rejected the module. This is a compiler bug if the artifact was produced by xir build."
        }
        "E0403" => {
            "Artifact metadata and the IR inside disagree (triple or CPU). The artifact was modified or produced by a different tool."
        }
        "E0404" => "A file could not be read or written.",
        "E0501" => {
            "ORC JIT failed to create the session, add the module, or resolve a symbol. An unresolved symbol usually means an `ext fn` that the process does not export."
        }
        "E0601" => {
            "A value allocated inside a loop iteration flows to a place that outlives the iteration (a variable declared outside the loop, the return value, or a spawned task). Each iteration's region is freed when the iteration ends. Allocate the buffer before the loop and fill it with copy(dst, src)."
        }
        "E0602" => {
            "Task handles (task[T]) never leave the scope that spawned them: they cannot be parameters, return values or task results. The scope joins all its tasks before it returns."
        }
        "E0701" => {
            "`sync fn` asserts the function never suspends, but it calls something that may: a suspending builtin (sleep_ms, yield_now, read_file, write_file, wait), `spawn`, or an async function. Remove `sync` or the suspending call."
        }
        "E0801" => {
            "A constant path passed to read_file/write_file is outside the build's fs allow-list (--fs-allow). At run time every path is checked again (and enforced with Landlock where available); a denied access returns error code 13 (EACCES)."
        }
        "E0901" => {
            "A replaced module must keep its interface (function names, parameter and return types, async-ness, aliasing). The running generation stays in use; restart the program to change the interface."
        }
        "E0902" => "Only the main file uses modules. A module cannot `use` another module.",
        "E0903" => {
            "The module is not available: `use name` loads name.xr next to the main file, and `name.f()` needs `use name`."
        }
        "R0001" => {
            "Runtime trap: integer arithmetic overflowed. Overflow checks are always on; widen the type or restructure the computation."
        }
        "R0002" => "Runtime trap: integer division or remainder by zero.",
        "R0003" => "Runtime trap: array index out of bounds.",
        "R0004" => "Runtime trap: shift amount is greater than or equal to the bit width.",
        "R0005" => "Runtime trap: `as` conversion target cannot represent the value.",
        "R0006" => {
            "Runtime trap: val(r) on a res holding an error, or fail(0) (0 means success; error codes are nonzero)."
        }
        "R0007" => {
            "Leak check at exit failed: tasks, regions or coroutine frames are still alive. This is a compiler or runtime bug."
        }
        "R0008" => {
            "Deadlock: every task is blocked and no timer or IO can wake one. This is a runtime bug (task handles cannot form cycles)."
        }
        "R0009" => "Out of memory while allocating a coroutine frame.",
        "R0010" => {
            "A replaced module generation was called after it was unloaded. This is a runtime bug."
        }
        _ => return None,
    })
}
