#!/usr/bin/env python3
"""Architecture and contract checks for ichigo-patcher (stdlib only, runs in about a second).

Why this exists: the invariants below used to live only in reviewers' heads and in
docs/STATE-MACHINES.md. Each rule turns one of them into a failing check with a file:line and a
"how to fix" hint. Rules were chosen because each one guards something that already broke once or
that the README promises (typed errors, no panics, no unsafe, layered modules).

Usage:
  build-aux/check-contracts.py              run every rule (exit 0 = all pass, 1 = violations)
  build-aux/check-contracts.py --list       one line per rule: id and what it protects
  build-aux/check-contracts.py --only ID    run a single rule (repeatable)
  build-aux/check-contracts.py --graph      print the module import graph with layer numbers
  build-aux/check-contracts.py --bless-api  rewrite docs/public-api.txt after an intentional API change
  build-aux/check-contracts.py --self-test  prove every rule can fail (mutates a temp copy)
  build-aux/check-contracts.py --root DIR   check another checkout (default: this repository)

Output format, one line per violation:  RULE-ID  path:line  message
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_ROOT = os.path.dirname(HERE)

# ---------------------------------------------------------------------------------------------
# Architecture table. This is the one place that says which module may depend on which.
# A dependency may point at the SAME or a LOWER layer; same-layer edges between different modules
# must be listed in SAME_LAYER_EDGES. Add a module? Give it a layer here or `layers` fails.
# ---------------------------------------------------------------------------------------------
LAYERS = {
    # 0: error type and path/allocation guards.
    "error": 0, "safety": 0,
    # 1: primitives. Bytes, checksums, codecs, threads. Know nothing about formats.
    "utils::fadler_tables": 1, "utils::types": 1, "utils::binary": 1, "utils::diff_info": 1,
    "utils::compression": 1, "utils::checksum": 1, "utils::mt": 1,
    # 2: header parsing (incl. the W26 head) and the shared step/cover engines.
    "utils::header": 2, "utils::window_info": 2, "utils::patch::step_engine": 2, "utils::patch::cover_engine": 2,
    # 3: one module per diff format.
    "utils::patch::h13": 3, "utils::patch::sf20": 3, "utils::patch::w26": 3,
    "utils::patch::dir": 3, "utils::patch::krdir": 3, "utils::create::krdir": 3,
    # 4: public patchers. 5: format auto-detection. 6: crate root (re-exports only).
    "patchers": 4, "patchers::hdiff": 4, "patchers::krdiff": 4,
    "auto": 5,
    "": 6,
}
# (importer, imported) pairs that are allowed although they do not point to a lower layer.
SAME_LAYER_EDGES = {
    # Layer 1 is a small DAG of primitives; `no-cycles` keeps it acyclic.
    ("utils::checksum", "utils::fadler_tables"), ("utils::checksum", "utils::types"),
    ("utils::binary", "utils::types"), ("utils::compression", "utils::types"),
    ("utils::diff_info", "utils::types"), ("utils::mt", "utils::types"),
    ("safety", "error"),
    # The KrDiff creator writes path tables with the encoder that sits next to its decoder.
    ("utils::create::krdir", "utils::patch::krdir"),
    # The W26 head parser reads varints with the step engine; the header calls the head parser.
    ("utils::window_info", "utils::patch::step_engine"), ("utils::header", "utils::window_info"),
    # Directory diffs wrap the single-file engines.
    ("utils::patch::dir", "utils::patch::sf20"), ("utils::patch::dir", "utils::patch::w26"),
    # Patchers share the types declared in patchers/mod.rs.
    ("patchers::hdiff", "patchers"), ("patchers::krdiff", "patchers"),
    ("patchers::hdiff", "error"), ("patchers::krdiff", "error"),
}
# Upward edges that exist today. Each one is a known wart; do not add to this list, remove from it.
# (Empty since the W26 head parser moved to utils/window_info.rs.)
UPWARD_EDGES = {}

# Pure `mod a; mod b;` files: they declare children and import nothing, so they have no layer.
CONTAINERS = {"utils", "utils::create", "utils::patch"}

# `#[allow(...)]` sites that exist today: (file, lint) -> how many. New ones must be justified here.
ALLOWED_LINTS = {
    ("crates/ichigo-patcher/src/lib.rs", "dead_code"): 1,  # krdiff off: shared helpers go unused
    ("crates/ichigo-patcher/src/utils/patch/krdir.rs", "dead_code"): 1,
    ("crates/ichigo-patcher/src/utils/patch/w26.rs", "clippy::too_many_arguments"): 3,
    ("crates/ichigo-patcher/src/utils/patch/cover_engine.rs", "clippy::too_many_arguments"): 2,
    ("crates/ichigo-patcher/src/utils/compression.rs", "dead_code"): 2,
    ("crates/ichigo-patcher/src/utils/compression.rs", "unreachable_patterns"): 1,
    ("crates/ichigo-patcher/src/utils/compression.rs", "unused_mut, unused_variables"): 2,
    ("crates/ichigo-patcher/src/utils/checksum.rs", "unreachable_patterns"): 1,
    ("crates/ichigo-patcher/src/utils/create/krdir.rs", "clippy::too_many_arguments"): 1,
    ("crates/ichigo-patcher/src/utils/types.rs", "dead_code"): 3,
}
# The legacy `bool` APIs (`apply()`, `create()`) report on stderr; nothing else may print.
ALLOWED_PRINTS = {
    "crates/ichigo-patcher/src/patchers/hdiff.rs": 1,
    "crates/ichigo-patcher/src/patchers/krdiff.rs": 2,
}
# `src` limits count production lines only (the `#[cfg(test)]` module is excluded), so adding tests or
# running rustfmt never trips the rule. Integration test files are limited by their total length.
# Library modules allowed to create, truncate, rename or delete files and directories. Everything else
# (header parsing, the step/W26/H13/SF20 engines, digests, codecs, detection) writes only through the
# `Write` it is given, so "nothing is created before validation finishes" can be reasoned about locally.
FS_EFFECT_MODULES = {
    "patchers/hdiff.rs", "patchers/krdiff.rs", "utils/patch/dir.rs", "utils/patch/krdir.rs",
    "utils/patch/cover_engine.rs", "utils/create/krdir.rs", "utils/binary.rs",
}
# Tests whose deletion or rename would silently remove protection for an invariant. (file, test, invariant)
CRITICAL_TESTS = [
    ("utils/mt.rs", "window_prefetcher_drop_with_pending_requests_does_not_hang", "no deadlock when a patch fails early (D10)"),
    ("utils/mt.rs", "threaded_reader_producer_panic_is_an_error_not_eof", "a dead decoder thread is not a clean EOF (D10)"),
    ("utils/mt.rs", "threaded_reader_error_is_sticky_not_eof", "a failed stream never looks finished"),
    ("utils/mt.rs", "threaded_writer_reports_the_real_io_error", "disk-full surfaces as itself"),
    ("patchers/hdiff.rs", "existing_temp_file_is_refused_and_left_alone", "one writer per destination (D12)"),
    ("patchers/hdiff.rs", "failed_commit_cleans_up", "no temp file survives a failed rename"),
    ("utils/binary.rs", "a_varint_wider_than_64_bits_is_an_error_not_zero", "hostile varints are errors (D8)"),
    ("utils/binary.rs", "full_64_bit_values_round_trip_through_the_i64_reader", "64-bit digests keep wraparound semantics"),
    ("utils/patch/w26.rs", "schedule_matches_the_reference_implementation", "MetaRing refill schedule (S6)"),
    ("utils/patch/w26.rs", "ring_never_loses_or_clobbers_metadata", "MetaRing never overwrites live metadata"),
    ("utils/window_info.rs", None, "W26 head parsing is tested"),
    ("utils/types.rs", None, "header validation is tested"),
]
CRITICAL_INTEGRATION_TESTS = [
    ("options_never_produce_an_invalid_pipeline", "contracts.rs", "PatchOptions can never configure an invalid pipeline"),
    ("diff_info_display_is_stable", "contracts.rs", "DiffInfo's printed form is a contract"),
    ("single_file_output_is_flushed_to_disk_by_default", "contracts.rs", "durability default (D11)"),
    ("garbage_diff_is_rejected_and_leaves_no_output", "robustness.rs", "failed apply leaves no output"),
    ("tmp_file_does_not_survive_failure", "robustness.rs", "failed apply leaves no temp file"),
    ("compressed_section_without_codec_is_unsupported_before_writing", "preflight.rs", "refuse before creating anything (D3)"),
]
PUBLIC_API_FILE = "docs/public-api.txt"
PUBLIC_TYPES = {"HDiff", "KrDiff", "Patcher", "PatchOptions", "DiffInfo", "DiffFormat", "Error"}
MAX_AGENTS_LINES = 90  # AGENTS.md is loaded into every agent session: every line costs context everywhere
MAX_LINES = {"src": 800, "tests": 1000}  # measured on rustfmt-formatted code: largest is 695
FEATURE_AGGREGATES = {"default", "full", "codec-all", "hash-all"}  # no README row needed

LIB = "crates/ichigo-patcher"
CLI = "crates/ichigo-patcher-cli"
CI_FILE = ".github/workflows/ci.yml"


class Repo:
    """Read-only view of a checkout with the helpers every rule needs."""

    def __init__(self, root):
        self.root = os.path.abspath(root)
        self._text = {}

    def path(self, rel):
        return os.path.join(self.root, rel)

    def exists(self, rel):
        return os.path.exists(self.path(rel))

    def text(self, rel):
        if rel not in self._text:
            try:
                with open(self.path(rel), encoding="utf-8") as f:
                    self._text[rel] = f.read()
            except OSError:
                self._text[rel] = ""
        return self._text[rel]

    def files(self, rel_dir, suffix):
        out = []
        base = self.path(rel_dir)
        for d, _, names in os.walk(base):
            for n in names:
                if n.endswith(suffix):
                    out.append(os.path.relpath(os.path.join(d, n), self.root).replace(os.sep, "/"))
        return sorted(out)

    def rust_sources(self):
        return self.files(LIB + "/src", ".rs") + self.files(CLI + "/src", ".rs")

    def production(self, rel):
        """Source text with the trailing `#[cfg(test)] mod tests { ... }` blanked (same line count)."""
        t = self.text(rel)
        i = t.find("#[cfg(test)]")
        if i < 0:
            return t
        return t[:i] + re.sub(r"[^\n]", " ", t[i:])


def line_of(text, pos):
    return text.count("\n", 0, pos) + 1


def strip_comments(text):
    """Blank `//` comments and string literals' contents so token scans do not match prose."""
    def blank(m):  # same length, same newlines, so line numbers stay valid
        return re.sub(r"[^\n]", " ", m.group())
    text = re.sub(r"//[^\n]*", blank, text)
    text = re.sub(r"'(?:\\.|[^'\\\n])'", blank, text)  # char literals such as '"'
    return re.sub(r'"(?:\\[\s\S]|[^"\\])*"', lambda m: '"' + blank(m)[1:-1] + '"', text)


# ---------------------------------------------------------------------------------------------
# Module graph
# ---------------------------------------------------------------------------------------------
def module_of(rel):
    """crates/ichigo-patcher/src/utils/patch/w26.rs -> utils::patch::w26 (mod.rs -> its directory)."""
    prefix = LIB + "/src/"
    if not rel.startswith(prefix):
        return None
    parts = rel[len(prefix):-3].split("/")
    if parts[-1] == "mod":
        parts = parts[:-1]
    if parts == ["lib"]:
        return ""
    return "::".join(parts)


def lib_modules(repo):
    mods = {}
    for rel in repo.files(LIB + "/src", ".rs"):
        m = module_of(rel)
        if m is not None:
            mods[m] = rel
    return mods


def reexports(repo):
    """Names that lib.rs re-exports at the crate root -> the module that really defines them."""
    out = {}
    for m in re.finditer(r"^pub use ([\w:]+?)(?:::\{([^}]*)\}|::(\w+));", repo.text(LIB + "/src/lib.rs"), re.M):
        mod, group, single = m.group(1), m.group(2), m.group(3)
        for name in ([n.strip() for n in group.split(",") if n.strip()] if group else [single]):
            out[name] = mod
    return out


def resolve(path, mods, reexp):
    """`utils::types::Foo` -> `utils::types`; `Error` (crate root) -> `error`. None if unknown."""
    if path and path.split("::")[0] in reexp and path.split("::")[0] not in {m.split("::")[0] for m in mods if m}:
        path = reexp[path.split("::")[0]]
    parts = path.split("::")
    for n in range(len(parts), 0, -1):
        cand = "::".join(parts[:n])
        if cand in mods:
            return cand
    return None


def crate_paths(text):
    """Every `crate::a::b::c` path in `text`, with `crate::a::{b, c}` expanded to `a::b`, `a::c`."""
    out = []
    for m in re.finditer(r"crate::((?:\w+::)*)(?:\{([^}]*)\}|(\w+))", text):
        prefix = m.group(1)
        names = [n.strip().split("::")[0].split(" ")[0] for n in m.group(2).split(",")] if m.group(2) else [m.group(3)]
        for n in names:
            if n:
                out.append((prefix + n, line_of(text, m.start())))
    return out


def import_edges(repo):
    """{(importer, imported): first line} for production code, plus the module table."""
    mods = lib_modules(repo)
    reexp = reexports(repo)
    edges = {}
    for rel in repo.files(LIB + "/src", ".rs"):
        me = module_of(rel)
        if me == "":  # lib.rs only re-exports; it is allowed to see everything
            continue
        text = strip_comments(repo.production(rel))
        for path, line in crate_paths(text):
            target = resolve(path, mods, reexp)
            if target is None or target == me:
                continue
            edges.setdefault((me, target), (rel, line))
    return edges, mods


# ---------------------------------------------------------------------------------------------
# Rules. Each takes a Repo and returns [(path, line, message)].
# ---------------------------------------------------------------------------------------------
RULES = []


def rule(rule_id, why):
    def deco(fn):
        RULES.append((rule_id, why, fn))
        return fn
    return deco


@rule("unsafe-forbidden", "README promises `#![forbid(unsafe_code)]`; no `unsafe` token anywhere")
def r_unsafe(repo):
    out = []
    if "#![forbid(unsafe_code)]" not in repo.text(LIB + "/src/lib.rs"):
        out.append((LIB + "/src/lib.rs", 1, "missing #![forbid(unsafe_code)]"))
    for crate in (LIB, CLI):
        if not re.search(r'unsafe_code\s*=\s*"forbid"', repo.text(crate + "/Cargo.toml")):
            out.append((crate + "/Cargo.toml", 1, '[lints.rust] must set unsafe_code = "forbid"'))
    for rel in repo.rust_sources() + repo.files(LIB + "/tests", ".rs"):
        t = strip_comments(repo.text(rel))
        for m in re.finditer(r"\bunsafe\b", t):
            out.append((rel, line_of(t, m.start()), "`unsafe` is forbidden; use a safe alternative"))
    return out


@rule("no-panic", "hostile diffs must produce `Error`, never a panic: no unwrap/expect/panic!/assert! outside tests")
def r_panic(repo):
    out = []
    pat = re.compile(r"\.unwrap\(\)|\.expect\(|\bpanic!|\btodo!|\bunimplemented!|\bunreachable!|(?<!debug_)\bassert(?:_eq|_ne)?!")
    for rel in repo.rust_sources():
        t = strip_comments(repo.production(rel))
        for m in pat.finditer(t):
            out.append((rel, line_of(t, m.start()),
                        f"`{m.group().strip('.(')}` can panic in production code; return an Error "
                        "(see docs/CHANGING.md, 'Errors, not panics')"))
    return out


@rule("layers", "modules only depend on same or lower layers (table at the top of this file)")
def r_layers(repo):
    edges, mods = import_edges(repo)
    out = []
    for m in sorted(mods):
        if m not in LAYERS and m not in CONTAINERS:
            out.append((mods[m], 1, f"module `{m}` has no layer; add it to LAYERS in build-aux/check-contracts.py"))
    for (a, b), (rel, line) in sorted(edges.items()):
        if a not in LAYERS or b not in LAYERS:
            continue
        la, lb = LAYERS[a], LAYERS[b]
        if lb < la or (a, b) in SAME_LAYER_EDGES:
            continue
        if (a, b) in UPWARD_EDGES:
            continue
        kind = "upward" if lb > la else "same-layer"
        out.append((rel, line, f"{kind} dependency `{a}` (layer {la}) -> `{b}` (layer {lb}); "
                               "move the shared item down, or justify it in SAME_LAYER_EDGES"))
    for (a, b) in UPWARD_EDGES:  # a known wart that disappeared must leave the list
        if (a, b) not in edges:
            out.append(("build-aux/check-contracts.py", 1, f"UPWARD_EDGES lists `{a}` -> `{b}` but it no longer exists; remove it"))
    return out


@rule("no-cycles", "the module import graph is acyclic")
def r_cycles(repo):
    edges, _ = import_edges(repo)
    graph = {}
    for (a, b) in edges:
        if (a, b) not in UPWARD_EDGES:  # declared debt is reported by `layers`, not as a cycle
            graph.setdefault(a, []).append(b)
    state, stack, found = {}, [], []

    def visit(n):
        state[n] = 1
        stack.append(n)
        for nxt in sorted(graph.get(n, [])):
            if state.get(nxt) == 1:
                found.append(stack[stack.index(nxt):] + [nxt])
            elif nxt not in state:
                visit(nxt)
        stack.pop()
        state[n] = 2

    for n in sorted(graph):
        if n not in state:
            visit(n)
    return [("crates/ichigo-patcher/src", 1, "import cycle: " + " -> ".join(c or "<root>" for c in cyc)) for cyc in found]


@rule("cli-public-api", "the CLI touches only the public API; no cross-crate reach into internals")
def r_cli(repo):
    out = []
    pub = set(reexports(repo)) | {"Error", "Result", "error", "patchers", "prelude"}
    for rel in repo.files(CLI + "/src", ".rs"):
        t = strip_comments(repo.text(rel))
        for m in re.finditer(r"ichigo_patcher::(\w+)", t):
            if m.group(1) not in pub:
                out.append((rel, line_of(t, m.start()), f"`ichigo_patcher::{m.group(1)}` is not part of the public API"))
    return out


@rule("no-dyn-error", "the library returns the typed `Error`, not `Box<dyn Error>`")
def r_dyn_error(repo):
    out = []
    for rel in repo.files(LIB + "/src", ".rs"):
        t = strip_comments(repo.production(rel))
        for m in re.finditer(r"Box<dyn\s+(?:std::)?(?:error::)?Error", t):
            out.append((rel, line_of(t, m.start()), "use ichigo_patcher::Error"))
    return out


@rule("no-print", "the library does not print; only the legacy bool APIs may write to stderr")
def r_print(repo):
    out, seen = [], {}
    for rel in repo.files(LIB + "/src", ".rs"):
        t = strip_comments(repo.production(rel))
        for m in re.finditer(r"\b(?:e?print(?:ln)?|dbg)!", t):
            seen[rel] = seen.get(rel, 0) + 1
            if seen[rel] > ALLOWED_PRINTS.get(rel, 0):
                out.append((rel, line_of(t, m.start()), "libraries must not print; return the information in an Error or DiffInfo"))
    return out


@rule("allow-ratchet", "`#[allow(...)]` is a debt list: new suppressions need a reason in ALLOWED_LINTS")
def r_allow(repo):
    out, counts = [], {}
    for rel in repo.rust_sources():
        t = repo.production(rel)
        for m in re.finditer(r"#!?\[(?:cfg_attr\([^,]+,\s*)?allow\(([^)]*)\)", t):
            lint = " ".join(m.group(1).split())
            key = (rel, lint)
            counts[key] = counts.get(key, 0) + 1
            if counts[key] > ALLOWED_LINTS.get(key, 0):
                out.append((rel, line_of(t, m.start()), f"new `allow({lint})`; fix the cause or add it to ALLOWED_LINTS with a reason"))
    for key, n in ALLOWED_LINTS.items():
        if counts.get(key, 0) < n:
            out.append(("build-aux/check-contracts.py", 1, f"ALLOWED_LINTS expects {n}x allow({key[1]}) in {key[0]}, found {counts.get(key, 0)}; lower the number"))
    return out


def cargo_features(repo):
    t = repo.text(LIB + "/Cargo.toml")
    m = re.search(r"^\[features\]\s*\n(.*?)(?=^\[)", t, re.M | re.S)
    return set(re.findall(r"^([\w-]+)\s*=", m.group(1), re.M)) if m else set()


@rule("features", "every `feature = \"x\"` is declared in Cargo.toml and every public feature is in the README")
def r_features(repo):
    out, declared = [], cargo_features(repo)
    for rel in repo.rust_sources() + repo.files(LIB + "/tests", ".rs"):
        t = repo.text(rel)
        for m in re.finditer(r'feature\s*=\s*"([^"]+)"', t):
            if m.group(1) not in declared:
                out.append((rel, line_of(t, m.start()), f"feature `{m.group(1)}` is not declared in {LIB}/Cargo.toml (typo?)"))
    readme = repo.text("README.md")
    for f in sorted(declared - FEATURE_AGGREGATES):
        if f"`{f}`" not in readme:
            out.append(("README.md", 1, f"feature `{f}` is declared in Cargo.toml but not documented in the README table"))
    return out


def error_variants(repo):
    t = repo.text(LIB + "/src/error.rs")
    m = re.search(r"pub enum Error \{(.*?)\n\}", t, re.S)
    return re.findall(r"^\s+(\w+)(?:\(|,)", m.group(1), re.M) if m else []


@rule("public-api-documented", "every name exported by lib.rs appears in docs/CONTRACTS.md")
def r_api_doc(repo):
    doc = repo.text("docs/CONTRACTS.md")
    if not doc:
        return [("docs/CONTRACTS.md", 1, "missing; it is the prose contract of the public API")]
    lib = repo.text(LIB + "/src/lib.rs")
    names = set(reexports(repo)) | set(re.findall(r"^pub mod (\w+);", lib, re.M))
    names |= {n for m in re.finditer(r"^\s*pub use crate::\{([^}]*)\};", lib, re.M) for n in [x.strip() for x in m.group(1).split(",")] if n}
    return [(LIB + "/src/lib.rs", 1, f"`{n}` is exported but not described in docs/CONTRACTS.md")
            for n in sorted(names) if f"`{n}`" not in doc]


@rule("error-variants", "every Error variant is built somewhere, mapped to an exit code, and in the README")
def r_variants(repo):
    out, variants = [], error_variants(repo)
    if not variants:
        return [(LIB + "/src/error.rs", 1, "could not find `pub enum Error`")]
    built = {v: 0 for v in variants}
    for rel in repo.files(LIB + "/src", ".rs"):
        if rel.endswith("/error.rs"):
            continue
        t = strip_comments(repo.production(rel))
        for v in variants:
            built[v] += len(re.findall(r"\bError::%s\b" % v, t))
    cli = strip_comments(repo.text(CLI + "/src/main.rs"))
    readme = repo.text("README.md")
    for v in variants:
        if v != "Io" and built[v] == 0:
            out.append((LIB + "/src/error.rs", 1, f"Error::{v} is never constructed outside error.rs (its exit code would be unreachable)"))
        if not re.search(r"\bE::%s\b" % v, cli):
            out.append((CLI + "/src/main.rs", 1, f"Error::{v} has no exit-code arm; the `_ => 1` fallback would hide it"))
        if f"`{v}`" not in readme:
            out.append(("README.md", 1, f"Error::{v} is missing from the README error list"))
    return out


@rule("exit-codes", "the exit codes in `ichigo-patcher --help` are exactly the ones the code can return")
def r_exit(repo):
    main = repo.text(CLI + "/src/main.rs")
    m = re.search(r"EXIT CODES:\n(.*?)\n\";", main, re.S)
    if not m:
        return [(CLI + "/src/main.rs", 1, "usage text has no `EXIT CODES:` block")]
    documented = {int(d) for d in re.findall(r"(?<![\w-])(\d)(?=\s+[a-zA-Z])", m.group(1))}
    prod = strip_comments(repo.production(CLI + "/src/main.rs"))
    returned = {0, 1, 2} | {int(d) for d in re.findall(r"E::\w+\([^)]*\)(?:\s*\|\s*E::\w+\([^)]*\))*\s*=>\s*(\d+)", prod)}
    out = []
    for c in sorted(documented ^ returned):
        where = "documented but never returned" if c in documented else "returned but undocumented"
        out.append((CLI + "/src/main.rs", line_of(main, m.start()), f"exit code {c} is {where}"))
    return out


@rule("file-size", f"files stay reviewable (src <= {MAX_LINES['src']} production lines, tests <= {MAX_LINES['tests']})")
def r_size(repo):
    out = []
    for rel in repo.rust_sources():
        text = repo.text(rel)
        cut = text.find("#[cfg(test)]")
        n = (text if cut < 0 else text[:cut]).count("\n") + 1
        if n > MAX_LINES["src"]:
            out.append((rel, n, f"{n} production lines; split along a state boundary instead of growing the file"))
    for rel in repo.files(LIB + "/tests", ".rs"):
        n = repo.text(rel).count("\n") + 1
        if n > MAX_LINES["tests"]:
            out.append((rel, n, f"{n} lines; split the test file by topic"))
    return out


@rule("tests-present", "every integration test file runs at least one #[test]; both crates have unit tests")
def r_tests(repo):
    out = []
    for rel in repo.files(LIB + "/tests", ".rs"):
        if rel.endswith("/common/mod.rs"):
            continue
        if "#[test]" not in repo.text(rel):
            out.append((rel, 1, "no #[test] in this file (is it dead?)"))
    for rel in (LIB + "/src/lib.rs", CLI + "/src/main.rs"):
        crate_src = repo.files(os.path.dirname(rel), ".rs")
        if not any("#[test]" in repo.text(f) for f in crate_src):
            out.append((rel, 1, "crate has no unit tests"))
    return out


def toml_values(text, key):
    return re.findall(r'^%s\s*=\s*"([^"]+)"' % key, text, re.M)


@rule("toolchain-sync", "rust-version, rust-toolchain.toml and CI name the same compiler")
def r_toolchain(repo):
    out = []
    versions = set(toml_values(repo.text("Cargo.toml"), "rust-version") + toml_values(repo.text(LIB + "/Cargo.toml"), "rust-version"))
    if len(versions) != 1:
        return [("Cargo.toml", 1, f"rust-version differs between manifests: {sorted(versions)}")]
    msrv = versions.pop()
    channel = (toml_values(repo.text("rust-toolchain.toml"), "channel") or [""])[0]
    if not channel.startswith(msrv + "."):
        out.append(("rust-toolchain.toml", 1, f"channel `{channel}` does not match rust-version {msrv}"))
    ci = repo.text(CI_FILE)
    for m in re.finditer(r"^\s*container:\s*rust:(\d+(?:\.\d+)*)", ci, re.M):
        if m.group(1) != channel:
            out.append((CI_FILE, line_of(ci, m.start()), f"CI uses rust:{m.group(1)} but rust-toolchain.toml pins {channel}"))
    return out


@rule("ci-entrypoint", "CI runs build-aux/check.sh, so a green local check means a green CI")
def r_ci(repo):
    ci = repo.text(CI_FILE)
    out = []
    if "build-aux/check.sh" not in ci:
        out.append((CI_FILE, 1, "CI does not call build-aux/check.sh"))
    if re.search(r"^\s*(?:-\s+)?(?:run:\s*)?cargo (?:test|check|clippy)", ci, re.M):
        out.append((CI_FILE, 1, "cargo steps live in build-aux/check.sh only; do not duplicate them in CI"))
    return out


@rule("docs-links", "relative links and `path/like/this.rs` references in README and docs/ point at real files")
def r_docs(repo):
    out = []
    all_files = set()
    for d, dirs, names in os.walk(repo.root):
        dirs[:] = [x for x in dirs if x not in (".git", "target")]
        for n in names:
            all_files.add(os.path.relpath(os.path.join(d, n), repo.root).replace(os.sep, "/"))
    docs = [d for d in ("README.md", "AGENTS.md", "CLAUDE.md") if repo.exists(d)] + repo.files("docs", ".md")
    for rel in docs:
        t = repo.text(rel)
        base = os.path.dirname(rel)
        for m in re.finditer(r"\]\(([^)#\s]+)(?:#[^)]*)?\)", t):
            target = m.group(1)
            if "://" in target or target.startswith("mailto:"):
                continue
            if os.path.normpath(os.path.join(base, target)).replace(os.sep, "/") not in all_files and not repo.exists(os.path.join(base, target)):
                out.append((rel, line_of(t, m.start()), f"broken link `{target}`"))
        for m in re.finditer(r"`([\w./-]+/[\w.-]+\.(?:rs|toml|md|sh|py|yml))(?::\d+)?`", t):
            ref = m.group(1).removeprefix("./")
            if ref not in all_files and not any(f.endswith("/" + ref) for f in all_files):
                out.append((rel, line_of(t, m.start()), f"`{ref}` does not exist"))
    return out


@rule("module-docs", "every source and test file starts with `//!` saying what it is for (the cheapest map an agent can read)")
def r_module_docs(repo):
    out = []
    files = repo.rust_sources() + repo.files(LIB + "/tests", ".rs")
    for rel in files:
        t = repo.text(rel)
        if t.count("\n") < 15 and rel.endswith("/mod.rs"):
            continue  # a list of `mod` lines needs no description
        if not t.lstrip().startswith("//!"):
            out.append((rel, 1, "no `//!` module doc: say which layer it is, what it owns and what must not change"))
    return out


@rule("agent-entry", "AGENTS.md exists, stays short, CLAUDE.md points at it, and the check.sh modes it names exist")
def r_agent_entry(repo):
    out = []
    if not repo.exists("AGENTS.md"):
        return [("AGENTS.md", 1, "missing: the file agents read first")]
    t = repo.text("AGENTS.md")
    n = t.count("\n") + 1
    if n > MAX_AGENTS_LINES:
        out.append(("AGENTS.md", n, f"{n} lines (max {MAX_AGENTS_LINES}); move detail to docs/ and link it"))
    if "@AGENTS.md" not in repo.text("CLAUDE.md"):
        out.append(("CLAUDE.md", 1, "must contain `@AGENTS.md` so Claude Code loads the same instructions"))
    modes = set(re.findall(r"^\s+(\w+)\)\s*$", repo.text("build-aux/check.sh"), re.M))
    for m in re.finditer(r"build-aux/check\.sh (\w+)", t):
        if m.group(1) not in modes:
            out.append(("AGENTS.md", line_of(t, m.start()), f"`check.sh {m.group(1)}` is not a mode of build-aux/check.sh"))
    return out


@rule("tests-mapped", "every integration test file is named in docs/CHANGING.md's test map")
def r_tests_mapped(repo):
    doc = repo.text("docs/CHANGING.md")
    out = []
    for rel in repo.files(LIB + "/tests", ".rs"):
        name = os.path.basename(rel)
        if rel.endswith("/common/mod.rs"):
            continue
        if f"`{name}`" not in doc:
            out.append((rel, 1, f"add `{name}` to the test map in docs/CHANGING.md (what it proves, what it needs)"))
    return out


@rule("thread-ownership", "threads, channels and locks exist only in utils/mt.rs, where every worker is joined in Drop (D10)")
def r_threads(repo):
    out, seen = [], set()
    pat = re.compile(r"\bstd::thread\b|\bthread::(?:spawn|scope|Builder)\b|\bsync_channel\b|\bmpsc\b|\bMutex\b|\bRwLock\b|\bArc\b|\bAtomic[A-Z]\w*|\bJoinHandle\b")
    for rel in repo.rust_sources():
        if rel.endswith("utils/mt.rs"):
            continue
        t = strip_comments(repo.production(rel))
        m = pat.search(t)
        if m and rel not in seen:
            seen.add(rel)
            out.append((rel, line_of(t, m.start()), f"`{m.group()}` outside utils/mt.rs: concurrency has one owner; put the worker there with a Drop that joins it"))
    return out


@rule("no-ambient-state", "library behaviour depends only on its arguments: no env vars, clock, process control or globals")
def r_ambient(repo):
    out = []
    pat = re.compile(r"\bstd::env\b|\benv::(?:var|args)|\bstd::process\b|\bprocess::exit|\bSystemTime\b|\bInstant\b|\bstatic\s+mut\b|\bthread_local!|\bOnceLock\b|\bOnceCell\b|\bLazyLock\b|\blazy_static!")
    for rel in repo.files(LIB + "/src", ".rs"):
        t = strip_comments(repo.production(rel))
        for m in pat.finditer(t):
            out.append((rel, line_of(t, m.start()), f"`{m.group()}`: ambient state makes patches non-reproducible; pass it in through PatchOptions or keep it in the CLI"))
    return out


@rule("fs-effects", "only the apply/create modules create, truncate, rename or delete files (see FS_EFFECT_MODULES)")
def r_fs(repo):
    out = []
    pat = re.compile(r"\bfs::(?:write|remove_file|remove_dir_all|remove_dir|rename|create_dir_all|create_dir|copy|set_permissions|hard_link)\(|\bFile::create(?:_new)?\(|\bOpenOptions::new\(|\.set_len\(|\b(?:create_dir_all|remove_file|rename)\(")
    for rel in repo.files(LIB + "/src", ".rs"):
        short = rel[len(LIB + "/src/"):]
        if short in FS_EFFECT_MODULES:
            continue
        t = strip_comments(repo.production(rel))
        m = pat.search(t)
        if m:
            out.append((rel, line_of(t, m.start()), f"`{m.group().rstrip('(')}` here: engines and parsers write only through the `Write` they are given; move the file effect to an apply module or extend FS_EFFECT_MODULES with a reason"))
    return out


@rule("critical-tests", "the tests that guard past bugs and decisions (CRITICAL_TESTS) still exist and still run")
def r_critical(repo):
    out = []

    def has_test(text, name):
        m = re.search(r"((?:[ \t]*#\[[^\n]*\]\s*\n)+)[ \t]*(?:pub )?fn " + re.escape(name) + r"\b", text)
        return bool(m) and "#[test]" in m.group(1) and "#[ignore" not in m.group(1)

    for short, name, why in CRITICAL_TESTS:
        rel = LIB + "/src/" + short
        text = repo.text(rel)
        if not text:
            out.append((rel, 1, f"file missing; it holds the test for: {why}"))
        elif name is None:
            if "#[test]" not in text:
                out.append((rel, 1, f"no unit tests left: {why}"))
        elif not has_test(text, name):
            out.append((rel, 1, f"test `{name}` is gone or no longer a plain #[test] ({why}); restore it, or update CRITICAL_TESTS in the same change with the reason"))
    for name, file, why in CRITICAL_INTEGRATION_TESTS:
        rel = LIB + "/tests/" + file
        if not has_test(repo.text(rel), name):
            out.append((rel, 1, f"test `{name}` is gone or no longer a plain #[test] ({why}); restore it, or update CRITICAL_INTEGRATION_TESTS in the same change with the reason"))
    return out


def public_api(repo):
    """One normalised line per public item of the types in PUBLIC_TYPES (signatures, pub fields, variants)."""
    items = []
    for rel in sorted(repo.files(LIB + "/src", ".rs")):
        t = strip_comments(repo.production(rel))
        impls = [(m.start(), re.sub(r"<.*", "", m.group(1)).split()[-1]) for m in re.finditer(r"^impl(?:<[^>]*>)?\s+([^{]+?)\s*(?:where[^{]*)?\{", t, re.M)]
        for m in re.finditer(r"\bpub\s+fn\s+\w+", t):
            owner = None
            for pos, name in impls:
                if pos < m.start():
                    owner = name
            if owner not in PUBLIC_TYPES or re.search(r"\bfor\b", t[max(0, t.rfind("impl", 0, m.start())):m.start()].split("\n", 1)[0]):
                continue
            depth, i = 0, m.start()
            while i < len(t) and not (depth == 0 and t[i] in "{;"):
                depth += {"(": 1, ")": -1, "<": 0}.get(t[i], 0)
                i += 1
            items.append(f"fn {owner}::" + " ".join(t[m.start() + len(m.group().split("fn")[0]) + 2:i].split()).replace("( ", "(").replace(", )", ")").replace(",)", ")"))
        for m in re.finditer(r"((?:#\[[^\]]*\]\s*)*)pub\s+(struct|enum)\s+(\w+)[^{;]*\{", t):
            if m.group(3) not in PUBLIC_TYPES:
                continue
            depth, i, body = 1, m.end(), []
            while i < len(t) and depth:
                depth += {"{": 1, "}": -1}.get(t[i], 0)
                body.append(t[i])
                i += 1
            body = "".join(body)
            attrs = " ".join(re.findall(r"non_exhaustive", m.group(1)))
            items.append(f"{m.group(2)} {m.group(3)}" + (f" [{attrs}]" if attrs else ""))
            if m.group(2) == "struct":
                for f in re.finditer(r"\bpub\s+(\w+)\s*:\s*([^,\n]+),", body):
                    items.append(f"field {m.group(3)}.{f.group(1)}: {' '.join(f.group(2).split())}")
            else:
                for v in re.finditer(r"^\s{4}([A-Z]\w*)", body, re.M):
                    items.append(f"variant {m.group(3)}::{v.group(1)}")
    return sorted(set(items))


@rule("public-api-snapshot", f"the public methods, fields and variants of the API types match {PUBLIC_API_FILE}; change it on purpose")
def r_api_snapshot(repo):
    want = [l for l in repo.text(PUBLIC_API_FILE).splitlines() if l and not l.startswith("#")]
    have = public_api(repo)
    out = []
    hint = "intentional? run `python3 build-aux/check-contracts.py --bless-api`, then update docs/CONTRACTS.md (and tests/contracts.rs) in the same change"
    for line in sorted(set(have) - set(want)):
        out.append((PUBLIC_API_FILE, 1, f"new public item `{line}`: {hint}"))
    for line in sorted(set(want) - set(have)):
        out.append((PUBLIC_API_FILE, 1, f"public item removed or changed `{line}`: breaking for callers; {hint}"))
    return out


def cmd_bless_api(root):
    repo = Repo(root)
    body = "\n".join(public_api(repo))
    with open(repo.path(PUBLIC_API_FILE), "w", encoding="utf-8") as f:
        f.write("# Public surface of the API types (generated: python3 build-aux/check-contracts.py --bless-api).\n"
                "# Checked by the public-api-snapshot rule. A diff here is an API change: review it as one.\n" + body + "\n")
    print(f"wrote {PUBLIC_API_FILE}")


# ---------------------------------------------------------------------------------------------
# Driver
# ---------------------------------------------------------------------------------------------
def run(root, only=None):
    repo = Repo(root)
    results = []
    for rule_id, _, fn in RULES:
        if only and rule_id not in only:
            continue
        for path, line, msg in fn(repo):
            results.append((rule_id, path, line, msg))
    return results


def cmd_graph(root):
    edges, mods = import_edges(Repo(root))
    for m in sorted(mods, key=lambda x: (LAYERS.get(x, 99), x)):
        deps = sorted(b for (a, b) in edges if a == m)
        print(f"L{LAYERS.get(m, '?')}  {m or '<root>':<28} -> {', '.join(d or '<root>' for d in deps) or '-'}")


# Each mutation: (rule that must fire, file, function(text) -> text). Prepending keeps the change
# in production code; appending after `#[cfg(test)]` would be (correctly) ignored.
def _prepend(snippet):
    return lambda t: snippet + "\n" + t


SELF_TESTS = [
    ("unsafe-forbidden", LIB + "/src/safety.rs", _prepend("unsafe fn boom() {}")),
    ("no-panic", LIB + "/src/utils/mt.rs", _prepend("fn boom() { None::<u8>.unwrap(); }")),
    ("no-panic", LIB + "/src/utils/mt.rs", _prepend("fn boom() { assert!(false); }")),
    ("layers", LIB + "/src/utils/checksum.rs", _prepend("use crate::auto::Patcher;")),
    ("layers", LIB + "/src/utils/patch/h13.rs", _prepend("use crate::utils::patch::w26::W26_MAGIC;")),
    ("no-cycles", LIB + "/src/error.rs", _prepend("use crate::safety::safe_join;")),
    ("cli-public-api", CLI + "/src/main.rs", _prepend("use ichigo_patcher::utils::header::Header;")),
    ("no-dyn-error", LIB + "/src/auto.rs", _prepend("fn f() -> Result<(), Box<dyn std::error::Error>> { Ok(()) }")),
    ("no-print", LIB + "/src/auto.rs", _prepend('fn f() { println!("x"); }')),
    ("allow-ratchet", LIB + "/src/auto.rs", _prepend("#[allow(dead_code)]\nfn f() {}")),
    ("features", LIB + "/src/auto.rs", _prepend('#[cfg(feature = "bogus")]\nfn f() {}')),
    ("public-api-documented", "docs/CONTRACTS.md", lambda t: t.replace("`Patcher`", "Patcher")),
    ("error-variants", LIB + "/src/error.rs", lambda t: t.replace("    LimitExceeded(String),\n", "    LimitExceeded(String),\n    Fresh(String),\n", 1)),
    ("error-variants", CLI + "/src/main.rs", lambda t: t.replace("            E::ChecksumMismatch(_) => 5,\n", "", 1)),
    ("exit-codes", CLI + "/src/main.rs", lambda t: t.replace("  2 usage error ", "  9 usage error ", 1)),
    ("file-size", LIB + "/src/auto.rs", lambda t: "\n" * 900 + t),
    ("tests-present", LIB + "/tests/empty_example.rs", lambda t: "fn nothing() {}\n"),
    ("toolchain-sync", "rust-toolchain.toml", lambda t: t.replace("1.88.0", "1.77.0")),
    ("ci-entrypoint", CI_FILE, lambda t: t.replace("build-aux/check.sh", "true")),
    ("thread-ownership", LIB + "/src/auto.rs", _prepend("use std::thread;")),
    ("no-ambient-state", LIB + "/src/auto.rs", _prepend('fn f() { let _ = std::env::var("X"); }')),
    ("fs-effects", LIB + "/src/utils/patch/w26.rs", _prepend('fn f() { let _ = std::fs::remove_file("x"); }')),
    ("fs-effects", LIB + "/src/utils/header.rs", _prepend('fn f() { let _ = std::fs::File::create("x"); }')),
    ("critical-tests", LIB + "/src/patchers/hdiff.rs", lambda t: t.replace("fn failed_commit_cleans_up", "fn failed_commit_cleans_up_renamed", 1)),
    ("critical-tests", LIB + "/src/utils/mt.rs", lambda t: t.replace("    #[test]\n    fn window_prefetcher_drop_with_pending", "    fn window_prefetcher_drop_with_pending", 1)),
    ("public-api-snapshot", LIB + "/src/patchers/hdiff.rs", lambda t: t.replace("    pub fn try_apply(&self)", "    pub fn sneaky(&self) {}\n\n    pub fn try_apply(&self)", 1)),
    ("public-api-snapshot", LIB + "/src/error.rs", lambda t: t.replace("    LimitExceeded(String),\n", "    LimitExceeded(String),\n    Fresh2(String),\n", 1)),
    ("module-docs", LIB + "/src/utils/checksum.rs", lambda t: t.replace("//!", "//", 1)),
    ("agent-entry", "AGENTS.md", lambda t: t + "\nRun `build-aux/check.sh turbo` before you push.\n"),
    ("agent-entry", "CLAUDE.md", lambda t: t.replace("@AGENTS.md", "")),
    ("tests-mapped", LIB + "/tests/unmapped_example.rs", lambda t: "//! x\n#[test]\nfn t() {}\n"),
    ("docs-links", "README.md", lambda t: t + "\nSee [nothing](docs/NOPE.md) and `crates/nope/src/none.rs`.\n"),
]


def cmd_self_test(root):
    base = run(root)
    if base:
        print("self-test needs a clean tree first:")
        for r in base:
            print("  %s  %s:%s  %s" % r)
        return 1
    failures = 0
    for rule_id, rel, mutate in SELF_TESTS:
        tmp = tempfile.mkdtemp(prefix="ichigo-contracts-")
        try:
            dst = os.path.join(tmp, "repo")
            shutil.copytree(root, dst, ignore=shutil.ignore_patterns(".git", "target"))
            target = os.path.join(dst, rel)
            old = open(target, encoding="utf-8").read() if os.path.exists(target) else ""
            new = mutate(old)
            if new == old and os.path.exists(target):
                print(f"FAIL {rule_id}: mutation of {rel} changed nothing (update SELF_TESTS)")
                failures += 1
                continue
            os.makedirs(os.path.dirname(target), exist_ok=True)
            with open(target, "w", encoding="utf-8") as f:
                f.write(new)
            fired = {r[0] for r in run(dst)}
            ok = rule_id in fired
            print(f"{'ok  ' if ok else 'FAIL'} {rule_id:<16} mutation in {rel}")
            failures += 0 if ok else 1
        finally:
            shutil.rmtree(tmp, ignore_errors=True)
    print(f"{len(SELF_TESTS) - failures}/{len(SELF_TESTS)} mutations detected")
    return 1 if failures else 0


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", default=DEFAULT_ROOT)
    ap.add_argument("--only", action="append", metavar="ID")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--graph", action="store_true")
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--bless-api", action="store_true", help="rewrite the public API snapshot after an intentional change")
    a = ap.parse_args()
    if a.list:
        for rule_id, why, _ in RULES:
            print(f"{rule_id:<16} {why}")
        return 0
    if a.graph:
        cmd_graph(a.root)
        return 0
    if a.self_test:
        return cmd_self_test(a.root)
    if a.bless_api:
        cmd_bless_api(a.root)
        return 0
    known = {r[0] for r in RULES}
    for o in a.only or []:
        if o not in known:
            print(f"unknown rule '{o}'; known: {', '.join(sorted(known))}", file=sys.stderr)
            return 2
    results = run(a.root, a.only)
    for r in results:
        print("%s  %s:%s  %s" % r)
    n_rules = len(a.only) if a.only else len(RULES)
    if results:
        why = {r[0]: r[1] for r in RULES}
        print("\nwhat the failing rules protect (docs/CHANGING.md has the fix recipes):", file=sys.stderr)
        for rid in sorted({r[0] for r in results}):
            print(f"  {rid}: {why[rid]}", file=sys.stderr)
        print(f"\ncontracts: {len(results)} violation(s) in {len({r[0] for r in results})} of {n_rules} rule(s)", file=sys.stderr)
        return 1
    print(f"contracts: {n_rules} rules passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
