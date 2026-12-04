#!/usr/bin/env python3
"""Select macOS workspace coverage; uncertainty always selects it."""

import json
import os
from pathlib import PurePosixPath
import re
import subprocess
import sys
import tomllib


# Dedicated platform backends/fixtures and the Homebrew install-method updater.
# Shared callers, machines, session actors and filesystem helpers are NOT here.
MACOS_FILES = set("""
crates/c6-core/src/update.rs
crates/c6-memex/tests/it/main.rs
crates/c6-tools/src/background/introspection.rs
""".split())

# Cross-platform crates with native Darwin implementations. Cargo.lock has no
# target cfg metadata; supplement Apple package names and manifest target tables
# with this explicit inventory. This is not a blanket transitive libc closure.
NATIVE_DEPS = set("""
cc chrono cpufeatures dirs dirs-sys errno etcetera filedescriptor filetime
gethostname getrandom iana-time-zone is-terminal libc libproc libsqlite3-sys
memmap2 mio nix notify parking_lot_core portable-atomic portable-pty process-wrap
ring rustix rustls-native-certs rustls-platform-verifier serial2 shared_library
signal-hook signal-hook-registry socket2 sysinfo tempfile tokio whoami xattr
""".split())
APPLE_NAME = re.compile(r"^(?:core-foundation|security-framework|system-configuration|objc|dispatch|mach2|darwin|apple|kqueue)(?:[-_0-9]|$)|^protoc-bin-vendored-macos-")
PLATFORM = re.compile(r'target_os\s*=\s*"macos"|target_vendor\s*=\s*"apple"')


def mac_condition(condition):
    # A shared cfg(unix) is not macOS-specific. A Unix-but-not-Linux branch is.
    condition = mask_rust(condition, literals=False)
    if PLATFORM.search(condition) or re.search(r"apple|darwin|macos", condition, re.I):
        return True
    if re.search(r"\btarget_(?:os|vendor)\b", condition) and re.search(r"\bnot\s*\(", condition):
        bare = condition.strip()
        if bare.startswith("(") and bare.endswith(")"):
            bare = bare[1:-1]
        wrapped = bare if re.fullmatch(r"cfg\s*\(.*\)", bare, re.S) else "cfg(" + bare + ")"
        return target_value(wrapped) is not False and target_value(wrapped, os_name="linux") is not True
    return False


def mask_rust(source, literals=True):
    """Erase comments/literals, preserving offsets/newlines for a brace scan."""
    chars = list(source)
    token = re.compile(r'//|/\*|(?:br|cr|r)\#*"|"|\'(?:\\(?:u\{[^}]*\}|x[0-9a-fA-F]{2}|.)|[^\\\'\n])\'')
    pos = 0
    while match := token.search(source, pos):
        start = match.start()
        text = match.group()
        end = match.end()
        if text == "//":
            end = source.find("\n", end)
            if end < 0:
                end = len(source)
        elif text == "/*":
            depth = 1
            while depth:
                part = re.search(r"/\*|\*/", source[end:])
                if not part:
                    raise ValueError("unterminated Rust comment")
                depth += 1 if part.group() == "/*" else -1
                end += part.end()
        elif text.endswith('"') and text != '"':
            delimiter = '"' + "#" * text.count("#")
            finish = source.find(delimiter, end)
            if finish < 0:
                raise ValueError("unterminated Rust raw string")
            end = finish + len(delimiter)
        elif text == '"':
            while end < len(source):
                if source[end] == "\\":
                    end += 2
                elif source[end] == '"':
                    end += 1
                    break
                else:
                    end += 1
            else:
                raise ValueError("unterminated Rust string")
        if literals or text in {"//", "/*"}:
            for i in range(start, end):
                if chars[i] != "\n":
                    chars[i] = " "
        pos = end
    return "".join(chars)


def pairs(code):
    stack, matched = [], {}
    for i, char in enumerate(code):
        if char in "({[":
            stack.append((char, i))
        elif char in ")}]":
            if not stack or "({["[")}]".index(char)] != stack[-1][0]:
                raise ValueError("uncertain Rust delimiter nesting")
            _, start = stack.pop()
            matched[start] = i
    if stack:
        raise ValueError("unclosed Rust scope")
    return matched


def item_boundary(code, start, matched, field=False):
    """Find an item's body/semicolon, ignoring parameter and array-type syntax."""
    pos, angles = start, 0
    while pos < len(code):
        if code[pos] in "([":
            pos = matched[pos] + 1
        elif code[pos] == "<":
            angles += 1
            pos += 1
        elif code[pos] == ">" and (pos == 0 or code[pos - 1] != "-"):
            angles = max(0, angles - 1)
            pos += 1
        elif code[pos] == "{" and angles:
            # Const-generic expressions in a signature are not its body.
            pos = matched[pos] + 1
        elif code[pos] == "," and angles:
            pos += 1
        elif code[pos] in ";{" or (field and code[pos] in ",}"):
            if angles:
                raise ValueError("uncertain generic item boundary")
            return pos
        else:
            pos += 1
    raise ValueError("item has no boundary")


def rust_regions(source):
    """Return platform item's and enclosing function's inclusive line ranges.

    This is intentionally a lexical scan, not a Rust parser. Comments, normal/
    raw strings and character literals cannot affect brace matching. Malformed
    or ambiguous relevant syntax raises and selects coverage rather than skips.
    """
    code = mask_rust(source)
    cfgs = list(re.finditer(r"\bcfg(?:_attr)?!?\s*\(", code))
    if not cfgs:
        return []
    matched = pairs(code)
    opening_for = {end: start for start, end in matched.items()}
    functions = []
    for match in re.finditer(r"\bfn\s+[A-Za-z_]\w*", code):
        brace = item_boundary(code, match.end(), matched)
        if code[brace] == "{":
            functions.append((match.start(), matched[brace], brace))
    regions, platform_constants = [], []
    covered_until = -1
    for match in cfgs:
        if match.start() < covered_until:
            continue  # Nested cfg inside cfg_attr belongs to the outer attribute.
        opening = match.end() - 1
        closing = matched[opening]
        covered_until = closing + 1
        if not mac_condition(source[opening:closing + 1]):
            continue
        end = closing
        is_attribute = code[:match.start()].rstrip().endswith("#[")
        if is_attribute:
            region_start = code.rfind("#", 0, match.start())
            # Earlier attributes on the same item also control its macOS code.
            while True:
                previous = len(code[:region_start].rstrip()) - 1
                bracket = opening_for.get(previous)
                if previous < 0 or code[previous] != "]" or bracket is None or code[bracket - 1:bracket] != "#":
                    break
                region_start = bracket - 1
            # Skip this attribute's ], and any further attributes on the item.
            pos = closing + 1
            while pos < len(code) and code[pos].isspace():
                pos += 1
            if pos >= len(code) or code[pos] != "]":
                raise ValueError("uncertain cfg attribute")
            pos += 1
            while True:
                while pos < len(code) and code[pos].isspace():
                    pos += 1
                if code[pos:pos + 2] != "#[":
                    break
                pos = matched[pos + 1] + 1
            definition = re.match(r"(?:pub(?:\([^)]*\))?\s+)?(?:(?:unsafe|async|default|auto|const)\s+)*(?:fn|impl|struct|enum|mod|extern|trait|union)\b", code[pos:])
            boundary = item_boundary(code, pos, matched, field=not definition)
            if not definition and re.match(r"(?:pub(?:\([^)]*\))?\s+)?(?:const|static|let|use|type)\b", code[pos:]):
                # A braced initializer/import is not the end of its statement.
                while code[boundary] == "{":
                    boundary = item_boundary(code, matched[boundary] + 1, matched)
                if code[boundary] != ";":
                    raise ValueError("uncertain attributed statement")
            end = matched[boundary] if code[boundary] == "{" else boundary
            # Attribute on a function: don't promote to its surrounding impl,
            # module or a containing test function.
            attached = [f for f in functions if pos <= f[0] <= boundary]
            regions.append((region_start, end))
        else:
            attached = []
        containers = attached or [f for f in functions if f[0] <= match.start() <= f[1]]
        if containers:
            function = min(containers, key=lambda f: f[1] - f[0])
            regions.append((function[0], function[1]))
        elif not is_attribute:
            declaration = re.search(r"\b(?:const|static)\s+(?:mut\s+)?(\w+)[^;{}]*$", code[:match.start()])
            terminator = re.search(r"[;{}]", code[closing + 1:])
            if not declaration or not terminator or terminator.group() != ";":
                # cfg! in an unrecognised macro/item: cannot establish caller.
                raise ValueError("cfg expression outside a recognised item")
            regions.append((declaration.start(), closing + 1 + terminator.start()))
            platform_constants.append(declaration[1])
        regions.append((match.start(), end))
    for name in platform_constants:
        for start, end, _ in functions:
            if re.search(r"\b" + re.escape(name) + r"\b", code[start:end]):
                regions.append((start, end))
    return [(source.count("\n", 0, start) + 1, source.count("\n", 0, end) + 1) for start, end in regions]


def touches(ranges, regions):
    return any(a <= d and c <= b for a, b in ranges for c, d in regions)


def changed_lines(base, head, path):
    diff = git("diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--unified=0", base, head, "--", path)
    old, new = [], []
    for match in re.finditer(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@", diff, re.M):
        for ranges, start, count in ((old, match[1], match[2]), (new, match[3], match[4])):
            start, count = int(start), int(count) if count is not None else 1
            # An empty side has no changed lines: unchanged adjacent platform
            # functions must not turn an unrelated insertion into coverage.
            if count:
                ranges.append((start, start + count - 1))
    return old, new


def native_name(name):
    return name in NATIVE_DEPS or bool(APPLE_NAME.search(name))


def target_value(condition, os_name="macos"):
    """Three-valued target cfg evaluation; unknown predicates remain unknown."""
    condition = mask_rust(condition, literals=False).strip()
    cfg = re.fullmatch(r"cfg\s*\((.*)\)", condition, re.S)
    if not cfg:
        if "apple" in condition:
            return os_name == "macos"
        return False if re.search(r"linux|windows|android|wasm|ios", condition) else None
    tokens = re.findall(r'"[^"]*"|[A-Za-z_]\w*|[(),=]', cfg[1])
    pos = 0

    def expression():
        nonlocal pos
        name = tokens[pos]
        pos += 1
        if pos < len(tokens) and tokens[pos] == "(":
            pos += 1
            values = []
            while tokens[pos] != ")":
                values.append(expression())
                if tokens[pos] == ",":
                    pos += 1
                elif tokens[pos] != ")":
                    raise ValueError("uncertain target cfg")
            pos += 1
            if name == "all":
                return False if False in values else (None if None in values else True)
            if name == "any":
                return True if True in values else (None if None in values else False)
            if name == "not" and len(values) == 1:
                return None if values[0] is None else not values[0]
            return None
        if pos < len(tokens) and tokens[pos] == "=":
            value = tokens[pos + 1].strip('"')
            pos += 2
            if name == "target_arch":
                # Do not pretend both supported Mac architectures are active:
                # leave either unknown so combinations and negations fail open.
                return None if value in {"aarch64", "x86_64"} else False
            expected = {"target_os": os_name, "target_vendor": "apple" if os_name == "macos" else "unknown", "target_family": "unix"}
            return value == expected[name] if name in expected else None
        return {"unix": True, "windows": False}.get(name)

    value = expression()
    if pos != len(tokens):
        raise ValueError("uncertain target cfg suffix")
    return value


def mac_target(condition):
    return target_value(condition) is not False


def dependency_entry(alias, value, workspace):
    inherited = workspace.get(alias, {}) if isinstance(value, dict) and value.get("workspace") else {}
    package = value.get("package") if isinstance(value, dict) else None
    if package is None and isinstance(inherited, dict):
        package = inherited.get("package")
    return package or alias, (inherited, value)


def target_dependencies(manifest, workspace):
    names = set()
    for condition, sections in manifest.get("target", {}).items():
        if mac_condition(condition):
            for kind in ("dependencies", "dev-dependencies", "build-dependencies"):
                for alias, value in sections.get(kind, {}).items():
                    names.add(dependency_entry(alias, value, workspace)[0])
    return names


def dependencies(manifest, workspace):
    result = {}
    tables = [("root", manifest), ("workspace", manifest.get("workspace", {}))]
    tables += [(condition, sections) for condition, sections in manifest.get("target", {}).items() if mac_target(condition)]
    tables += [("patch:" + source, {"dependencies": entries}) for source, entries in manifest.get("patch", {}).items()]
    for scope, table in tables:
        for kind in ("dependencies", "dev-dependencies", "build-dependencies"):
            for alias, value in table.get(kind, {}).items():
                name, requirement = dependency_entry(alias, value, workspace)
                # Keep aliases distinct even when they resolve to one package.
                result[(scope, kind, alias, name)] = requirement
    for alias, value in manifest.get("replace", {}).items():
        name = alias.split(":")[0].split()[0]
        result[("replace", "dependencies", alias, name)] = value
    return result


def dependency_change(path, old, new, target_names, old_workspace=None, new_workspace=None):
    before, after = tomllib.loads(old), tomllib.loads(new)
    if path.endswith("Cargo.toml"):
        for condition in before.get("target", {}).keys() | after.get("target", {}).keys():
            if mac_condition(condition) and before.get("target", {}).get(condition) != after.get("target", {}).get(condition):
                return True
        left, right = dependencies(before, old_workspace or {}), dependencies(after, new_workspace or {})
        return any((native_name(key[3]) or key[3] in target_names) and left.get(key) != right.get(key)
                   for key in left.keys() | right.keys())
    packages = before.get("package", []) + after.get("package", [])
    sensitive = {p["name"] for p in packages if native_name(p["name"])} | target_names
    # External packages depending on an Apple framework have platform coupling.
    # Do NOT propagate ubiquitous libc/native dependencies to every pure-Rust
    # caller, or any workspace version bump would select macOS again.
    apple = {p["name"] for p in packages if APPLE_NAME.search(p["name"])}
    while True:
        parents = {p["name"] for p in packages if p.get("source") and
                   any(dep.split()[0] in apple for dep in p.get("dependencies", []))}
        if parents <= apple:
            break
        apple |= parents
    sensitive |= apple
    def normalized(package):
        if package is None:
            return None
        result = dict(package)
        # A native parent's reference text can change solely because a pure
        # Rust dependency was bumped. That does not change the native parent.
        result["dependencies"] = sorted(dep if dep.split()[0] in sensitive else dep.split()[0]
                                        for dep in package.get("dependencies", []))
        return result

    left = {(p["name"], p["version"], p.get("source")): p for p in before.get("package", [])}
    right = {(p["name"], p["version"], p.get("source")): p for p in after.get("package", [])}
    for key in left.keys() | right.keys():
        if key[0] in sensitive and normalized(left.get(key)) != normalized(right.get(key)):
            return True
    # Match non-platform package dependency edges by name, not version: bumping
    # a workspace package version must not look like removing/readding all its
    # unchanged native dependencies.
    for name in {p["name"] for p in packages} - sensitive:
        old_deps = {dep for p in before.get("package", []) if p["name"] == name for dep in p.get("dependencies", [])}
        new_deps = {dep for p in after.get("package", []) if p["name"] == name for dep in p.get("dependencies", [])}
        if any(dep.split()[0] in sensitive for dep in old_deps ^ new_deps):
            return True
    return False


def make_regions(source):
    regions, start = [], None
    lines = source.splitlines()
    for number, line in enumerate(lines, 1):
        if line and not line[0].isspace() and re.match(r"[^#:=]+:(?!=)", line):
            if start is not None:
                regions.append((start, number - 1))
            start = number if re.search(r"brew|macos|darwin", line.split(":", 1)[0], re.I) else None
        if re.match(r"(?:export\s+)?\w*(?:brew|macos|darwin)\w*\s*[:?+]?=", line, re.I):
            regions.append((number, number))
    if start is not None:
        regions.append((start, len(lines)))
    return regions


def sensitive_path(path):
    parts = PurePosixPath(path).parts
    return (
        any(re.search(r"(^|[-_.])(macos|apple|darwin)([-_.]|$)", p, re.I) for p in parts)
        or path in MACOS_FILES
        or PurePosixPath(path).name in {"rust-toolchain", "rust-toolchain.toml"}
        or path in {".config/nextest.toml", ".github/workflows/test.yml", ".github/workflows/ci.yml"}
        or path.startswith((".github/actions/rust/", ".cargo/", "packaging/brew/", "scripts/test-"))
        or path == "scripts/macos-test-coverage.py"
        or path.endswith(".plist")
    )


def git(*args):
    return subprocess.check_output(["git", *args], text=True, stderr=subprocess.DEVNULL)


def snapshot(ref, path):
    # Distinguish a genuinely absent file from an unreadable object.
    if not git("ls-tree", ref, "--", path):
        return ""
    return git("show", f"{ref}:{path}")


def manifest_targets(base, head):
    names = set()
    for ref in (base, head):
        workspace = tomllib.loads(snapshot(ref, "Cargo.toml")).get("workspace", {}).get("dependencies", {})
        for path in git("ls-tree", "-r", "--name-only", ref).splitlines():
            if PurePosixPath(path).name == "Cargo.toml":
                text = snapshot(ref, path)
                names |= target_dependencies(tomllib.loads(text), workspace)
    return names


def select(env):
    if env.get("FORCE_MACOS") == "true" or env.get("GITHUB_REF", "").startswith("refs/tags/"):
        return True, "release/tag"
    event = env.get("EVENT", "")
    if event not in {"push", "pull_request"}:
        return True, "nightly/manual/unknown event"
    base = env.get("PR_BASE" if event == "pull_request" else "BEFORE", "")
    head = env.get("PR_HEAD" if event == "pull_request" else "GITHUB_SHA", "")
    try:
        if not base or not head:
            return True, "missing base/head"
        git("cat-file", "-e", f"{base}^{{commit}}")
        git("cat-file", "-e", f"{head}^{{commit}}")
        if "[macos]" in git("log", "--format=%B", f"{base}..{head}").lower():
            return True, "[macos] commit token"
        # Disable rename detection so both old and new paths are inspected.
        paths = git("diff", "--no-renames", "--name-only", "-z", base, head).split("\0")
        if any(sensitive_path(p) for p in paths if p):
            return True, "platform/test infrastructure path"
        target_names = None
        for path in paths:
            if not path.endswith((".rs", "Cargo.toml", "Cargo.lock")) and path != "Makefile":
                continue
            old, new = snapshot(base, path), snapshot(head, path)
            if path.endswith(("Cargo.toml", "Cargo.lock")):
                if target_names is None:
                    target_names = manifest_targets(base, head)
                old_workspace = tomllib.loads(snapshot(base, "Cargo.toml")).get("workspace", {}).get("dependencies", {})
                new_workspace = tomllib.loads(snapshot(head, "Cargo.toml")).get("workspace", {}).get("dependencies", {})
                if dependency_change(path, old, new, target_names, old_workspace, new_workspace):
                    return True, f"macOS dependency: {path}"
                continue
            old_lines, new_lines = changed_lines(base, head, path)
            scanner = make_regions if path == "Makefile" else rust_regions
            if touches(old_lines, scanner(old)) or touches(new_lines, scanner(new)):
                return True, f"macOS hunk/function: {path}"
        return False, "unrelated change"
    except (OSError, subprocess.SubprocessError, UnicodeError, ValueError, KeyError, IndexError):
        return True, "history/diff/scope uncertain"


def main():
    # Read-only replay: no checkout, output file or builds, using current rules
    # against historical snapshots. Each pair can represent a whole push range.
    if len(sys.argv) == 4 and sys.argv[1] == "--dry-run":
        required, reason = select({"EVENT": "push", "BEFORE": sys.argv[2], "GITHUB_SHA": sys.argv[3]})
        print(json.dumps({"required": required, "reason": reason}))
        return
    required, reason = select(os.environ)
    systems = [] if os.environ.get("EVENT") == "schedule" else ["ubuntu-24.04"]
    if required:
        systems.append("macos-15")
    print(f"macOS tests required: {required} ({reason})")
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        output.write(f"required={str(required).lower()}\n")
        output.write(f"os={json.dumps(systems)}\n")


if __name__ == "__main__":
    main()
