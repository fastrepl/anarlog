#!/usr/bin/env python3

from __future__ import annotations

import argparse
import csv
import json
import re
import sys
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path


DESKTOP = Path(__file__).resolve().parents[2] / "apps" / "desktop"
SOURCE_LOCALE = "en"
FIRST_ARG_CALLS = {"t", "t_resolved", "t_shared", "tf", "tf_resolved"}
SECOND_ARG_CALLS = {
    "t_for",
    "t_for_shared",
    "t_resolved_for",
    "t_static",
    "tf_for",
    "tf_resolved_for",
}
PLACEHOLDER = re.compile(r"(?<!\{)\{([A-Za-z0-9_]+)\}(?!\})")
RICH_TAG = re.compile(r"</?\d+>")
INVARIANT_WORDS = re.compile(
    r"\b(?:Microsoft Teams|Google Meet|Google Calendar|Anarlog|Google|Apple|Microsoft|"
    r"Outlook|OpenAI|Anthropic|OpenRouter|Gemini|Slack|Zoom|Notion|GitHub|Linear|"
    r"Markdown|Obsidian|Deepgram|AssemblyAI|ElevenLabs|Mistral|Groq|Ollama|"
    r"LM Studio|Webex|HubSpot|Salesforce|Attio|Pipedrive|MCP|API|URL|SSO|SAML|SCIM|"
    r"DNS|TXT|JSON|CSV|PDF|SRT|VTT|ID|OK|Pro|Enterprise|AI|E2EE|CRM|LLM|STT)\b"
)


@dataclass
class Token:
    kind: str
    value: str
    line: int


@dataclass
class Reference:
    msgid: str
    path: str
    line: int
    origin: str


@dataclass
class Unresolved:
    path: str
    line: int
    expression: str


@dataclass
class Catalogs:
    po: dict[str, dict[str, str]]
    overlay: dict[str, dict[str, str]]
    errors: list[str] = field(default_factory=list)

    def effective(self, locale: str) -> dict[str, str]:
        catalog = dict(self.po.get(locale, {}))
        for msgid, msgstr in self.overlay.get(locale, {}).items():
            if not catalog.get(msgid) and msgstr:
                catalog[msgid] = msgstr
        return catalog


RAW_STRING = re.compile(r'b?r(#*)"')
CHAR = re.compile(r"'(\\u\{[0-9a-fA-F]+\}|\\x[0-9a-fA-F]{2}|\\.|[^\\'])'")
LIFETIME = re.compile(r"'[A-Za-z_]\w*")
UNICODE = re.compile(r"u\{([0-9a-fA-F_]+)\}")
ESCAPES = {"n": "\n", "t": "\t", "r": "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'"}


SIMPLE = re.compile(
    r"(?P<space>\s+)|(?P<comment>//[^\n]*)|(?P<id>[A-Za-z_]\w*)|(?P<num>\d[\w.]*)"
    r"|(?P<p>::|=>|==|!=|->|\.\.|.)",
    re.DOTALL,
)


def lex(source: str) -> list[Token]:
    tokens: list[Token] = []
    index = 0
    line = 1
    length = len(source)
    while index < length:
        char = source[index]
        if source.startswith("/*", index):
            depth = 1
            start = index
            index += 2
            while index < length and depth:
                if source.startswith("/*", index):
                    depth += 1
                    index += 2
                elif source.startswith("*/", index):
                    depth -= 1
                    index += 2
                else:
                    index += 1
            line += source.count("\n", start, index)
        elif (char in "br") and (raw := RAW_STRING.match(source, index)) is not None:
            end = source.index('"' + raw.group(1), raw.end())
            value = source[raw.end() : end]
            tokens.append(Token("str", value, line))
            line += value.count("\n")
            index = end + 1 + len(raw.group(1))
        elif char == '"' or source.startswith('b"', index):
            start = index
            index += 2 if char == "b" else 1
            value = []
            while source[index] != '"':
                if source[index] != "\\":
                    value.append(source[index])
                    index += 1
                    continue
                escape = source[index + 1]
                if escape == "\n":
                    index += 2
                    while source[index] in " \t\r\n":
                        index += 1
                elif escape == "u":
                    code = UNICODE.match(source, index + 1)
                    value.append(chr(int(code.group(1).replace("_", ""), 16)))
                    index = code.end()
                elif escape == "x":
                    value.append(chr(int(source[index + 2 : index + 4], 16)))
                    index += 4
                else:
                    value.append(ESCAPES.get(escape, escape))
                    index += 2
            tokens.append(Token("str", "".join(value), line))
            line += source.count("\n", start, index)
            index += 1
        elif char == "'":
            literal = CHAR.match(source, index) or LIFETIME.match(source, index)
            tokens.append(Token("char", literal.group(0), line))
            index = literal.end()
        else:
            match = SIMPLE.match(source, index)
            kind = match.lastgroup
            if kind == "space":
                line += match.group(0).count("\n")
            elif kind != "comment":
                tokens.append(Token(kind, match.group(0), line))
            index = match.end()
    return tokens


def is_punct(token: Token, value: str) -> bool:
    return token.kind == "p" and token.value == value


def matching(tokens: list[Token], start: int) -> int:
    opening = tokens[start].value
    closing = {"(": ")", "[": "]", "{": "}"}[opening]
    depth = 0
    for index in range(start, len(tokens)):
        if is_punct(tokens[index], opening):
            depth += 1
        elif is_punct(tokens[index], closing):
            depth -= 1
            if depth == 0:
                return index
    raise ValueError(f"unbalanced {opening} at line {tokens[start].line}")


def split_top_level(tokens: list[Token], separator: str = ",") -> list[list[Token]]:
    parts: list[list[Token]] = [[]]
    index = 0
    while index < len(tokens):
        token = tokens[index]
        if token.kind == "p" and token.value in "([{":
            end = matching(tokens, index)
            parts[-1].extend(tokens[index : end + 1])
            index = end + 1
            continue
        if is_punct(token, separator):
            parts.append([])
        else:
            parts[-1].append(token)
        index += 1
    return [part for part in parts if part]


def test_ranges(tokens: list[Token]) -> list[tuple[int, int]]:
    ranges = []
    index = 0
    while index < len(tokens) - 6:
        attribute = [token.value for token in tokens[index : index + 7]]
        if attribute != ["#", "[", "cfg", "(", "test", ")", "]"]:
            index += 1
            continue
        end = index + 7
        while not (is_punct(tokens[end], "{") or is_punct(tokens[end], ";")):
            if is_punct(tokens[end], "["):
                end = matching(tokens, end)
            end += 1
        if is_punct(tokens[end], "{"):
            end = matching(tokens, end)
        ranges.append((index, end))
        index = end + 1
    return ranges


def test_module_files(root: Path) -> set[Path]:
    declared = re.compile(
        r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;"
    )
    with_path = re.compile(r'#\[cfg\(test\)\]\s*#\[path\s*=\s*"([^"]+)"\]')
    files = set()
    for path in root.rglob("*.rs"):
        source = path.read_text(encoding="utf-8")
        parent = path.parent
        nested = parent / path.stem
        for match in declared.finditer(source):
            name = match.group(1)
            for candidate in (
                parent / f"{name}.rs",
                parent / name / "mod.rs",
                nested / f"{name}.rs",
                nested / name / "mod.rs",
            ):
                if candidate.exists():
                    files.add(candidate.resolve())
        for match in with_path.finditer(source):
            files.add((parent / match.group(1)).resolve())
    return files


@dataclass
class Function:
    name: str
    params: list[str]
    body: tuple[int, int]
    closure: bool


@dataclass
class SourceFile:
    path: str
    tokens: list[Token]
    functions: list[Function]
    tests: list[tuple[int, int]]
    positions: dict[int, int] = field(default_factory=dict)

    def position(self, token: Token, default: int) -> int:
        if not self.positions:
            self.positions = {
                id(current): index for index, current in enumerate(self.tokens)
            }
        return self.positions.get(id(token), default)

    def in_test(self, index: int) -> bool:
        return any(start <= index <= end for start, end in self.tests)

    def enclosing(self, index: int) -> list[Function]:
        found = [
            function
            for function in self.functions
            if function.body[0] <= index <= function.body[1]
        ]
        return sorted(found, key=lambda function: function.body[0], reverse=True)


def parameter_names(tokens: list[Token]) -> list[str]:
    names = []
    for part in split_top_level(tokens):
        while part and (part[0].value in {"&", "mut"} or part[0].kind == "char"):
            part = part[1:]
        names.append(part[0].value if part and part[0].kind == "id" else "")
    return names


def parse_functions(tokens: list[Token]) -> list[Function]:
    functions = []
    for index, token in enumerate(tokens):
        if token.kind == "id" and token.value == "fn" and index + 1 < len(tokens):
            name = tokens[index + 1].value
            cursor = index + 2
            if cursor < len(tokens) and is_punct(tokens[cursor], "<"):
                depth = 0
                while True:
                    if is_punct(tokens[cursor], "<"):
                        depth += 1
                    elif is_punct(tokens[cursor], ">"):
                        depth -= 1
                        if depth == 0:
                            break
                    cursor += 1
                cursor += 1
            if cursor >= len(tokens) or not is_punct(tokens[cursor], "("):
                continue
            close = matching(tokens, cursor)
            params = parameter_names(tokens[cursor + 1 : close])
            cursor = close + 1
            while cursor < len(tokens) and not (
                is_punct(tokens[cursor], "{") or is_punct(tokens[cursor], ";")
            ):
                if tokens[cursor].kind == "p" and tokens[cursor].value in "([":
                    cursor = matching(tokens, cursor)
                cursor += 1
            if cursor < len(tokens) and is_punct(tokens[cursor], "{"):
                functions.append(
                    Function(name, params, (cursor, matching(tokens, cursor)), False)
                )
        if (
            token.kind == "id"
            and token.value == "let"
            and index + 3 < len(tokens)
            and tokens[index + 1].kind == "id"
            and is_punct(tokens[index + 2], "=")
        ):
            cursor = index + 3
            if tokens[cursor].value == "move":
                cursor += 1
            if not is_punct(tokens[cursor], "|"):
                continue
            end = cursor + 1
            depth = 0
            while not (is_punct(tokens[end], "|") and depth == 0):
                if tokens[end].kind == "p" and tokens[end].value in "([{":
                    depth += 1
                elif tokens[end].kind == "p" and tokens[end].value in ")]}":
                    depth -= 1
                end += 1
            params = parameter_names(tokens[cursor + 1 : end])
            body_end = end + 1
            depth = 0
            while body_end < len(tokens):
                current = tokens[body_end]
                if current.kind == "p" and current.value in "([{":
                    depth += 1
                elif current.kind == "p" and current.value in ")]}":
                    if depth == 0:
                        break
                    depth -= 1
                elif is_punct(current, ";") and depth == 0:
                    break
                body_end += 1
            functions.append(
                Function(tokens[index + 1].value, params, (end + 1, body_end), True)
            )
    return functions


def strip_wrappers(tokens: list[Token]) -> list[Token]:
    while tokens and tokens[0].kind == "p" and tokens[0].value in "&*":
        tokens = tokens[1:]
    while tokens and tokens[0].kind == "id" and tokens[0].value in {"mut", "move"}:
        tokens = tokens[1:]
    if (
        len(tokens) > 4
        and is_punct(tokens[-4], ".")
        and tokens[-3].value in {"into", "to_owned", "to_string", "as_str", "clone"}
        and is_punct(tokens[-2], "(")
        and is_punct(tokens[-1], ")")
    ):
        tokens = tokens[:-4]
    return tokens


def block_tail(tokens: list[Token]) -> list[Token]:
    statements = split_top_level(tokens, ";")
    if not statements or (tokens and is_punct(tokens[-1], ";")):
        return []
    return statements[-1]


Value = tuple


def values(tokens: list[Token]) -> list[Value]:
    tokens = strip_wrappers(tokens)
    if not tokens:
        return []
    first = tokens[0]
    if len(tokens) == 1 and first.kind == "str":
        return [("str", first.value)]
    if len(tokens) == 1 and first.value == "None":
        return []
    if (
        len(tokens) > 2
        and first.value in {"unreachable", "panic", "todo"}
        and is_punct(tokens[1], "!")
    ):
        return []
    if first.kind == "id" and first.value == "if":
        results = []
        index = 1
        while index < len(tokens):
            if is_punct(tokens[index], "{"):
                end = matching(tokens, index)
                results.extend(values(block_tail(tokens[index + 1 : end])))
                index = end + 1
                if index < len(tokens) and tokens[index].value == "else":
                    index += 1
                    if index < len(tokens) and tokens[index].value == "if":
                        continue
                    if index < len(tokens) and is_punct(tokens[index], "{"):
                        end = matching(tokens, index)
                        results.extend(values(block_tail(tokens[index + 1 : end])))
                        return results
                return results
            if tokens[index].kind == "p" and tokens[index].value in "([":
                index = matching(tokens, index)
            index += 1
        return results
    if first.kind == "id" and first.value == "match":
        index = 1
        while not is_punct(tokens[index], "{"):
            if tokens[index].kind == "p" and tokens[index].value in "([":
                index = matching(tokens, index)
            index += 1
        end = matching(tokens, index)
        results = []
        cursor = index + 1
        while cursor < end:
            while cursor < end and not is_punct(tokens[cursor], "=>"):
                if tokens[cursor].kind == "p" and tokens[cursor].value in "([{":
                    cursor = matching(tokens, cursor)
                cursor += 1
            start = cursor + 1
            if start < end and is_punct(tokens[start], "{"):
                close = matching(tokens, start)
                results.extend(values(block_tail(tokens[start + 1 : close])))
                cursor = close + 1
            else:
                cursor = start
                while cursor < end and not is_punct(tokens[cursor], ","):
                    if tokens[cursor].kind == "p" and tokens[cursor].value in "([{":
                        cursor = matching(tokens, cursor)
                    cursor += 1
                results.extend(values(tokens[start:cursor]))
            if cursor < end and is_punct(tokens[cursor], ","):
                cursor += 1
        return results
    if is_punct(first, "{") and matching(tokens, 0) == len(tokens) - 1:
        return values(block_tail(tokens[1:-1]))
    if is_punct(first, "(") and matching(tokens, 0) == len(tokens) - 1:
        parts = split_top_level(tokens[1:-1])
        if len(parts) == 1:
            return values(parts[0])
        return [("tuple", [values(part) for part in parts])]
    if (
        first.kind == "id"
        and first.value in {"Some", "Ok", "Cow"}
        or (len(tokens) > 2 and tokens[1].value == "::" and tokens[0].value == "Cow")
    ):
        open_index = next(
            (position for position, token in enumerate(tokens) if is_punct(token, "(")),
            None,
        )
        if open_index is not None and matching(tokens, open_index) == len(tokens) - 1:
            return values(tokens[open_index + 1 : -1])
    if is_punct(first, "[") and matching(tokens, 0) == len(tokens) - 1:
        results = []
        for part in split_top_level(tokens[1:-1]):
            results.extend(values(part))
        return results
    return [("expr", tokens)]


class Resolver:
    def __init__(self, files: list[SourceFile]):
        self.files = files
        self.consts: dict[str, list[tuple[SourceFile, list[Token]]]] = defaultdict(list)
        self.functions: dict[str, list[tuple[SourceFile, Function]]] = defaultdict(list)
        self.memo: dict[tuple, tuple[set[str], list[str]]] = {}
        for source in files:
            tokens = source.tokens
            for function in source.functions:
                if not function.closure:
                    self.functions[function.name].append((source, function))
            for index, token in enumerate(tokens[:-3]):
                if (
                    token.kind == "id"
                    and token.value in {"const", "static"}
                    and tokens[index + 1].kind == "id"
                    and is_punct(tokens[index + 2], ":")
                    and not source.in_test(index)
                ):
                    end = index + 3
                    while not is_punct(tokens[end], "="):
                        end += 1
                    start = end + 1
                    end = self.statement_end(tokens, start)
                    self.consts[tokens[index + 1].value].append(
                        (source, tokens[start:end])
                    )

    @staticmethod
    def statement_end(tokens: list[Token], start: int) -> int:
        depth = 0
        end = start
        while end < len(tokens):
            current = tokens[end]
            if current.kind == "p" and current.value in "([{":
                depth += 1
            elif current.kind == "p" and current.value in ")]}":
                if depth == 0:
                    return end
                depth -= 1
            elif is_punct(current, ";") and depth == 0:
                return end
            end += 1
        return end

    def local_binding(
        self, source: SourceFile, index: int, name: str
    ) -> tuple[list[Token], int, int] | None:
        tokens = source.tokens
        scopes = source.enclosing(index)
        lower = scopes[0].body[0] if scopes else 0
        closed = 0
        for position in range(index - 1, lower, -1):
            token = tokens[position]
            if is_punct(token, "}"):
                closed += 1
            elif is_punct(token, "{") and closed:
                closed -= 1
            if closed or not (token.kind == "id" and token.value == "let"):
                continue
            end = position + 1
            depth = 0
            while end < index and not (is_punct(tokens[end], "=") and depth == 0):
                if tokens[end].kind == "p" and tokens[end].value in "([{":
                    depth += 1
                elif tokens[end].kind == "p" and tokens[end].value in ")]}":
                    depth -= 1
                elif is_punct(tokens[end], ";") and depth == 0:
                    break
                end += 1
            if end >= index or not is_punct(tokens[end], "="):
                continue
            pattern = tokens[position + 1 : end]
            if pattern and pattern[0].value == "mut":
                pattern = pattern[1:]
            colon = next(
                (
                    offset
                    for offset, current in enumerate(pattern)
                    if is_punct(current, ":")
                ),
                None,
            )
            statement_end = self.statement_end(tokens, end + 1)
            if statement_end >= index:
                continue
            if (
                len(pattern) >= 1
                and pattern[0].value == name
                and (len(pattern) == 1 or colon == 1)
            ):
                return tokens[end + 1 : statement_end], -1, position
            if pattern and is_punct(pattern[0], "("):
                parts = split_top_level(pattern[1 : matching(pattern, 0)])
                for slot, part in enumerate(parts):
                    if len(part) == 1 and part[0].value == name:
                        return tokens[end + 1 : statement_end], slot, position
        return None

    def resolve(
        self, source: SourceFile, index: int, expression: list[Token]
    ) -> tuple[set[str], list[str], list[str]]:
        found: set[str] = set()
        unresolved: list[str] = []
        origins: list[str] = []
        for value in values(expression):
            self.collect(source, index, value, found, unresolved, origins, 0, None)
        return found, unresolved, origins

    def collect(self, source, index, value, found, unresolved, origins, depth, slot):
        kind = value[0]
        if kind == "str":
            if slot is None:
                found.add(value[1])
            return
        if kind == "tuple":
            parts = value[1]
            if slot is not None and slot < len(parts):
                for part in parts[slot]:
                    self.collect(
                        source, index, part, found, unresolved, origins, depth, None
                    )
            else:
                unresolved.append("tuple")
            return
        tokens = value[1]
        if depth > 5 or not self.resolve_expression(
            source, index, tokens, found, unresolved, origins, depth, slot
        ):
            unresolved.append(render(tokens))

    def shared(self, key, entries, found, unresolved, origins, depth, slot):
        if key not in self.memo:
            self.memo[key] = (set(), [])
            shared_found: set[str] = set()
            shared_unresolved: list[str] = []
            for owner, position, expression in entries:
                for value in values(expression):
                    self.collect(
                        owner,
                        position,
                        value,
                        shared_found,
                        shared_unresolved,
                        [],
                        depth + 1,
                        slot,
                    )
            self.memo[key] = (shared_found, shared_unresolved)
        cached_found, cached_unresolved = self.memo[key]
        found |= cached_found
        unresolved.extend(cached_unresolved)
        origins.append(f"{key[0]} {key[1]}")

    def resolve_expression(
        self, source, index, tokens, found, unresolved, origins, depth, slot
    ):
        if len(tokens) >= 3 and is_punct(tokens[-2], ".") and tokens[-1].kind == "num":
            slot = int(tokens[-1].value)
            tokens = tokens[:-2]
        if (
            len(tokens) >= 4
            and is_punct(tokens[1], "[")
            and matching(tokens, 1) == len(tokens) - 1
        ):
            tokens = tokens[:1]
        if not tokens or tokens[-1].kind not in {"id", "p"}:
            return False
        if is_punct(tokens[-1], ")"):
            open_index = len(tokens) - 1
            balance = 0
            for position in range(len(tokens) - 1, -1, -1):
                if is_punct(tokens[position], ")"):
                    balance += 1
                elif is_punct(tokens[position], "("):
                    balance -= 1
                    if balance == 0:
                        open_index = position
                        break
            if open_index == 0 or tokens[open_index - 1].kind != "id":
                return False
            name = tokens[open_index - 1].value
            receiver = tokens[: open_index - 1]
            if receiver and not (
                [token.value for token in receiver] in (["self", "."], ["Self", "::"])
            ):
                return False
            local = [item for item in self.functions.get(name, []) if item[0] is source]
            if len(local) != 1:
                return False
            owner, function = local[0]
            body = owner.tokens[function.body[0] + 1 : function.body[1]]
            entries = [(owner, function.body[1] - 1, block_tail(body))]
            for position, token in enumerate(body):
                if token.kind == "id" and token.value == "return":
                    end = self.statement_end(body, position + 1)
                    entries.append(
                        (
                            owner,
                            function.body[0] + 1 + position,
                            body[position + 1 : end],
                        )
                    )
            self.shared(
                ("fn", name, source.path, slot),
                entries,
                found,
                unresolved,
                origins,
                depth,
                slot,
            )
            return True
        if tokens[-1].kind != "id":
            return False
        name = tokens[-1].value
        if len(tokens) == 1:
            binding = self.local_binding(
                source, source.position(tokens[0], index), name
            )
            if binding is not None:
                expression, binding_slot, position = binding
                origins.append(f"let {name}")
                for value in values(expression):
                    self.collect(
                        source,
                        position,
                        value,
                        found,
                        unresolved,
                        origins,
                        depth + 1,
                        binding_slot if binding_slot >= 0 else slot,
                    )
                return True
        if name in self.consts and (name.isupper() or len(tokens) == 1):
            entries = self.consts[name]
            local = [item for item in entries if item[0] is source]
            key = ("const", name, source.path if local else None, slot)
            self.shared(
                key,
                [(owner, 0, expression) for owner, expression in local or entries],
                found,
                unresolved,
                origins,
                depth,
                slot,
            )
            return True
        return False


def render(tokens: list[Token]) -> str:
    text = " ".join(
        json.dumps(token.value) if token.kind == "str" else token.value
        for token in tokens
    )
    return re.sub(r" ?(::|\.|\(|\)|\[|\]) ?", r"\1", text)[:160]


def source_literals(files: list[SourceFile]) -> set[str]:
    return {
        token.value
        for source_file in files
        for index, token in enumerate(source_file.tokens)
        if token.kind == "str" and not source_file.in_test(index)
    }


def load_sources(desktop: Path) -> list[SourceFile]:
    root = desktop / "src"
    skipped = test_module_files(root)
    files = []
    for path in sorted(root.rglob("*.rs")):
        if path.resolve() in skipped:
            continue
        tokens = lex(path.read_text(encoding="utf-8"))
        files.append(
            SourceFile(
                str(path.relative_to(desktop)),
                tokens,
                parse_functions(tokens),
                test_ranges(tokens),
            )
        )
    return files


def scan_references(
    files: list[SourceFile],
) -> tuple[list[Reference], list[Unresolved]]:
    resolver = Resolver(files)
    references: list[Reference] = []
    unresolved: list[Unresolved] = []
    wrappers: list[tuple[SourceFile, Function, int]] = []

    def record(source: SourceFile, index: int, argument: list[Token], origin: str):
        if len(argument) == 1 and argument[0].kind == "str":
            references.append(
                Reference(argument[0].value, source.path, argument[0].line, origin)
            )
            return
        stripped = strip_wrappers(argument)
        if len(stripped) == 1 and stripped[0].kind == "id":
            for function in source.enclosing(index):
                if stripped[0].value in function.params:
                    wrappers.append(
                        (source, function, function.params.index(stripped[0].value))
                    )
                    return
        found, missing, origins = resolver.resolve(source, index, argument)
        kind = "branch" if not origins else "dynamic"
        for msgid in sorted(found):
            references.append(Reference(msgid, source.path, argument[0].line, kind))
        for expression in missing:
            unresolved.append(Unresolved(source.path, argument[0].line, expression))

    for source in files:
        tokens = source.tokens
        for index in range(len(tokens) - 3):
            if not (
                tokens[index].value == "i18n"
                and is_punct(tokens[index + 1], "::")
                and tokens[index + 2].kind == "id"
                and tokens[index + 2].value in FIRST_ARG_CALLS | SECOND_ARG_CALLS
                and is_punct(tokens[index + 3], "(")
            ):
                continue
            if source.in_test(index):
                continue
            end = matching(tokens, index + 3)
            arguments = split_top_level(tokens[index + 4 : end])
            position = 0 if tokens[index + 2].value in FIRST_ARG_CALLS else 1
            if position < len(arguments):
                record(source, index, arguments[position], "literal")

    calls: dict[str, list[tuple[SourceFile, int]]] = defaultdict(list)
    for source in files:
        tokens = source.tokens
        for index in range(len(tokens) - 1):
            if (
                tokens[index].kind == "id"
                and is_punct(tokens[index + 1], "(")
                and (index == 0 or tokens[index - 1].value != "fn")
            ):
                calls[tokens[index].value].append((source, index))

    seen = set()
    while wrappers:
        source, function, slot = wrappers.pop()
        key = (source.path, function.name, function.body, slot)
        if key in seen:
            continue
        seen.add(key)
        scope = source.enclosing(function.body[0] - 1)
        limit = scope[0].body[1] if function.closure and scope else len(source.tokens)
        for target, index in calls.get(function.name, []):
            if target is not source or (
                function.closure and not function.body[1] < index <= limit
            ):
                continue
            if target.in_test(index):
                continue
            tokens = target.tokens
            end = matching(tokens, index + 1)
            arguments = split_top_level(tokens[index + 2 : end])
            method = index > 0 and is_punct(tokens[index - 1], ".")
            position = slot - 1 if method and function.params[:1] == ["self"] else slot
            if 0 <= position < len(arguments):
                record(target, index, arguments[position], "wrapper")
    return references, unresolved


def unescape_po(raw: str) -> str:
    out = []
    index = 0
    while index < len(raw):
        if raw[index] == "\\" and index + 1 < len(raw):
            out.append(ESCAPES.get(raw[index + 1], raw[index + 1]))
            index += 2
        else:
            out.append(raw[index])
            index += 1
    return "".join(out)


def parse_po(
    path: Path, errors: list[str]
) -> tuple[dict[str, str], dict[str, list[str]], str | None]:
    entries: dict[str, str] = {}
    references: dict[str, list[str]] = {}
    language = None
    msgid = msgstr = None
    field_name = None
    flags: set[str] = set()
    comments: list[str] = []
    special = False
    line_number = 0

    def flush():
        nonlocal msgid, msgstr, flags, comments, special
        if msgid is not None and (msgstr is not None or special):
            if msgid == "" and msgstr is not None:
                match = re.search(r"^Language: *(\S*)", msgstr, re.M)
                nonlocal language
                language = match.group(1) if match else None
            elif "fuzzy" in flags:
                errors.append(f"{path}: fuzzy entry {msgid!r}")
            elif special:
                errors.append(
                    f"{path}: msgctxt or plural entry {msgid!r} is ignored by build.rs"
                )
            else:
                if msgid in entries:
                    errors.append(f"{path}: duplicate msgid {msgid!r}")
                entries[msgid] = msgstr
                references[msgid] = comments
        msgid = msgstr = None
        flags = set()
        comments = []
        special = False

    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line_number += 1
        line = raw_line.strip()
        if not line:
            flush()
            field_name = None
        elif line.startswith("#,"):
            if field_name == "msgstr":
                flush()
                field_name = None
            flags |= {flag.strip() for flag in line[2:].split(",")}
        elif line.startswith("#:"):
            if field_name == "msgstr":
                flush()
                field_name = None
            comments.extend(line[2:].split())
        elif line.startswith("#"):
            if field_name == "msgstr":
                flush()
                field_name = None
        elif (
            line.startswith("msgctxt ")
            or line.startswith("msgid_plural ")
            or line.startswith("msgstr[")
        ):
            special = True
            field_name = "other"
        elif line.startswith("msgid "):
            if msgid is not None:
                flush()
            msgid = unescape_po(line[6:].strip()[1:-1])
            field_name = "msgid"
        elif line.startswith("msgstr "):
            msgstr = unescape_po(line[7:].strip()[1:-1])
            field_name = "msgstr"
        elif line.startswith('"') and line.endswith('"'):
            chunk = unescape_po(line[1:-1])
            if field_name == "msgid":
                msgid += chunk
            elif field_name == "msgstr":
                msgstr += chunk
        else:
            errors.append(f"{path}:{line_number}: unsupported PO line")
    flush()
    return entries, references, language


def parse_overlay(path: Path, errors: list[str]) -> dict[str, dict[str, str]]:
    tokens = lex(path.read_text(encoding="utf-8"))
    equals = next(index for index, token in enumerate(tokens) if is_punct(token, "="))
    start = next(
        index for index in range(equals, len(tokens)) if is_punct(tokens[index], "[")
    )
    overlay: dict[str, dict[str, str]] = {}
    for locale_block in split_top_level(tokens[start + 1 : matching(tokens, start)]):
        inner = locale_block[1:-1]
        locale = inner[0].value
        entries = overlay.setdefault(locale, {})
        array = next(index for index, token in enumerate(inner) if is_punct(token, "["))
        for pair in split_top_level(inner[array + 1 : matching(inner, array)]):
            msgid, msgstr = [part[0].value for part in split_top_level(pair[1:-1])]
            if msgid in entries:
                errors.append(
                    f"{path.name}: duplicate {locale} overlay msgid {msgid!r}"
                )
            entries[msgid] = msgstr
    return overlay


def supported_locales(desktop: Path) -> list[str]:
    source = (desktop / "src" / "i18n.rs").read_text(encoding="utf-8")
    block = re.search(
        r"SUPPORTED_DISPLAY_LOCALES: &\[&str\] = &\[(.*?)\];", source, re.S
    )
    return re.findall(r'"([^"]+)"', block.group(1))


def picker_locales(desktop: Path) -> list[str]:
    source = (desktop / "src" / "product" / "locale.rs").read_text(encoding="utf-8")
    block = re.search(
        r"pub const LANGUAGES: &\[\(&str, &str\)\] = &\[(.*?)\];", source, re.S
    )
    return re.findall(r'\("([^"]+)",', block.group(1))


def load_catalogs(
    desktop: Path,
) -> tuple[Catalogs, dict[str, list[str]], dict[str, str | None]]:
    errors: list[str] = []
    po = {}
    languages = {}
    source_references: dict[str, list[str]] = {}
    for directory in sorted((desktop / "locales").iterdir()):
        path = directory / "messages.po"
        if not path.is_file():
            continue
        entries, references, language = parse_po(path, errors)
        po[directory.name] = entries
        languages[directory.name] = language
        if directory.name == SOURCE_LOCALE:
            source_references = references
    overlay = parse_overlay(desktop / "i18n_native_overlay.rs", errors)
    return Catalogs(po, overlay, errors), source_references, languages


def source_text(catalogs: Catalogs, msgid: str) -> str:
    return catalogs.po.get(SOURCE_LOCALE, {}).get(msgid) or msgid


def structure(text: str) -> tuple[list[str], list[str]]:
    return sorted(set(PLACEHOLDER.findall(text))), sorted(RICH_TAG.findall(text))


def tags_paired(text: str) -> bool:
    open_tag = None
    for tag in RICH_TAG.findall(text):
        index = tag.strip("</>")
        if tag.startswith("</"):
            if open_tag != index:
                return False
            open_tag = None
        elif open_tag is not None:
            return False
        else:
            open_tag = index
    return open_tag is None


def check(desktop: Path) -> list[str]:
    catalogs, _, languages = load_catalogs(desktop)
    errors = list(catalogs.errors)
    supported = supported_locales(desktop)
    directories = sorted(catalogs.po)
    if supported != sorted(supported):
        errors.append("SUPPORTED_DISPLAY_LOCALES must stay sorted for binary search")
    if sorted(supported) != directories:
        missing = sorted(set(supported) - set(directories))
        extra = sorted(set(directories) - set(supported))
        errors.append(
            f"locale directories differ from SUPPORTED_DISPLAY_LOCALES: missing {missing}, extra {extra}"
        )
    for locale, language in languages.items():
        if language != locale:
            errors.append(f"locales/{locale}/messages.po declares Language: {language}")
    for locale in sorted(set(picker_locales(desktop)) - set(supported)):
        errors.append(f"language picker offers {locale}, which has no display catalog")
    for locale in sorted(set(catalogs.overlay) - set(supported)):
        errors.append(f"native overlay has unknown locale {locale}")

    source = catalogs.po.get(SOURCE_LOCALE, {})
    files = load_sources(desktop)
    references, _ = scan_references(files)
    literals = source_literals(files)
    missing: dict[str, list[str]] = defaultdict(list)
    for reference in references:
        if reference.msgid not in source:
            missing[reference.msgid].append(f"{reference.path}:{reference.line}")
    for msgid in sorted(
        {msgid for entries in catalogs.overlay.values() for msgid in entries}
        - set(source)
    ):
        if msgid in literals:
            missing.setdefault(msgid, []).append("i18n_native_overlay.rs")
    for msgid, places in sorted(missing.items()):
        errors.append(
            f"missing from locales/en/messages.po: {msgid!r} ({', '.join(sorted(set(places))[:3])})"
        )

    for locale in directories:
        if locale == SOURCE_LOCALE:
            continue
        for msgid, msgstr in catalogs.effective(locale).items():
            if not msgstr:
                continue
            expected = structure(source_text(catalogs, msgid))
            actual = structure(msgstr)
            if expected != actual:
                errors.append(
                    f"{locale} translation of {msgid!r} has placeholders/tags {actual}, expected {expected}"
                )
            elif not tags_paired(msgstr):
                errors.append(
                    f"{locale} translation of {msgid!r} has unpaired, crossing or nested rich tags"
                )
    return errors


def classify(
    catalogs: Catalogs, locale: str, msgid: str, effective: dict[str, str]
) -> str:
    text = source_text(catalogs, msgid)
    translated = effective.get(msgid)
    if locale == SOURCE_LOCALE:
        return "source"
    if not translated:
        return "fallback"
    if translated != text:
        return "translated"
    remainder = INVARIANT_WORDS.sub("", RICH_TAG.sub("", PLACEHOLDER.sub("", text)))
    return "invariant" if not re.search(r"[^\W\d_]", remainder) else "same_as_english"


def area(path: str) -> str:
    parts = Path(path).with_suffix("").parts[1:]
    return "/".join(parts[:2]) if parts else path


def inventory(
    desktop: Path, output: Path, revision: str, provisional: set[str]
) -> dict:
    catalogs, source_references, _ = load_catalogs(desktop)
    files = load_sources(desktop)
    references, unresolved = scan_references(files)
    supported = supported_locales(desktop)
    picker = set(picker_locales(desktop))
    source = catalogs.po[SOURCE_LOCALE]
    overlay_ids = {msgid for entries in catalogs.overlay.values() for msgid in entries}
    by_msgid: dict[str, list[Reference]] = defaultdict(list)
    for reference in references:
        by_msgid[reference.msgid].append(reference)
    literals = source_literals(files)
    referenced = set(by_msgid)
    legacy = {
        msgid for msgid in source if msgid not in referenced | overlay_ids | literals
    }
    stale_overlay = overlay_ids - referenced - literals
    displayed = referenced | (overlay_ids - stale_overlay) | (set(source) - legacy)
    every = sorted(set(source) | displayed)
    effective = {locale: catalogs.effective(locale) for locale in supported}
    output.mkdir(parents=True, exist_ok=True)
    (output / "todo").mkdir(exist_ok=True)

    matrix = {}
    message_rows = []
    for msgid in every:
        text = source_text(catalogs, msgid)
        placeholders, tags = structure(text)
        statuses = {
            locale: classify(catalogs, locale, msgid, effective[locale])
            for locale in supported
        }
        matrix[msgid] = {
            status: sorted(
                locale for locale, value in statuses.items() if value == status
            )
            for status in ("translated", "invariant", "same_as_english")
        }
        refs = by_msgid.get(msgid, [])
        if refs:
            reach = sorted({reference.origin for reference in refs})
        elif msgid in legacy:
            reach = ["legacy"]
        else:
            reach = ["unverified"]
        message_rows.append(
            {
                "msgid": msgid,
                "source_text": text if text != msgid else "",
                "placeholders": " ".join(placeholders),
                "rich_tags": " ".join(tags),
                "multiline": "yes" if "\n" in msgid else "",
                "in_en_po": "yes" if msgid in source else "",
                "overlay_locales": len(
                    [
                        locale
                        for locale, entries in catalogs.overlay.items()
                        if msgid in entries
                    ]
                ),
                "reachability": " ".join(reach),
                "provisional": "yes" if msgid in provisional else "",
                "areas": " ".join(sorted({area(reference.path) for reference in refs})),
                "references": " ".join(
                    sorted(
                        {f"{reference.path}:{reference.line}" for reference in refs}
                    )[:5]
                ),
                "po_references": " ".join(source_references.get(msgid, [])[:3]),
                "translated_locales": len(matrix[msgid]["translated"]),
                "invariant_locales": len(matrix[msgid]["invariant"]),
                "same_as_english_locales": len(matrix[msgid]["same_as_english"]),
            }
        )

    denominator = sorted(displayed - provisional)
    locale_rows = []
    for locale in supported:
        counts = defaultdict(int)
        todo = []
        for msgid in denominator:
            status = classify(catalogs, locale, msgid, effective[locale])
            counts[status] += 1
            if status in {"fallback", "same_as_english"}:
                todo.append(msgid)
        structure_errors = sum(
            1
            for msgid, msgstr in effective[locale].items()
            if locale != SOURCE_LOCALE
            and msgstr
            and structure(msgstr) != structure(source_text(catalogs, msgid))
        )
        locale_rows.append(
            {
                "locale": locale,
                "in_picker": "yes" if locale in picker else "",
                "overlay": "yes" if locale in catalogs.overlay else "",
                "denominator": len(denominator),
                "translated": counts["translated"],
                "invariant": counts["invariant"],
                "same_as_english": counts["same_as_english"],
                "fallback": counts["fallback"],
                "complete_percent": f"{100 * (counts['translated'] + counts['invariant']) / len(denominator):.1f}"
                if locale != SOURCE_LOCALE
                else "100.0",
                "structure_errors": structure_errors,
            }
        )
        if locale != SOURCE_LOCALE:
            with (output / "todo" / f"{locale}.csv").open(
                "w", newline="", encoding="utf-8"
            ) as handle:
                writer = csv.writer(handle)
                writer.writerow(
                    ["msgid", "source_text", "placeholders", "status", "references"]
                )
                for msgid in todo:
                    refs = by_msgid.get(msgid, [])
                    writer.writerow(
                        [
                            msgid,
                            source_text(catalogs, msgid),
                            " ".join(structure(source_text(catalogs, msgid))[0]),
                            classify(catalogs, locale, msgid, effective[locale]),
                            " ".join(
                                sorted(
                                    {
                                        f"{reference.path}:{reference.line}"
                                        for reference in refs
                                    }
                                )[:3]
                            ),
                        ]
                    )

    for name, rows in (("messages.csv", message_rows), ("locales.csv", locale_rows)):
        with (output / name).open("w", newline="", encoding="utf-8") as handle:
            writer = csv.DictWriter(handle, fieldnames=list(rows[0]))
            writer.writeheader()
            writer.writerows(rows)
    with (output / "dynamic-sites.csv").open(
        "w", newline="", encoding="utf-8"
    ) as handle:
        writer = csv.writer(handle)
        writer.writerow(["path", "line", "expression"])
        for site in unresolved:
            writer.writerow([site.path, site.line, site.expression])
    summary = {
        "revision": revision,
        "supported_locales": len(supported),
        "picker_locales": len(picker),
        "overlay_locales": sorted(catalogs.overlay),
        "en_po_entries": len(source),
        "referenced_msgids": len(referenced),
        "overlay_msgids": len(overlay_ids),
        "display_denominator": len(denominator),
        "provisional": sorted(provisional),
        "unresolved_dynamic_sites": len(unresolved),
        "missing_from_en_po": sorted(displayed - set(source)),
        "unverified_msgids": len(displayed - referenced),
        "legacy_en_po_entries": sorted(legacy),
        "stale_overlay_msgids": sorted(stale_overlay),
    }
    (output / "matrix.json").write_text(
        json.dumps(matrix, ensure_ascii=False, sort_keys=True), encoding="utf-8"
    )
    (output / "summary.json").write_text(
        json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    return summary


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Check desktop i18n source catalog and structure."
    )
    parser.add_argument("--desktop", type=Path, default=DESKTOP)
    parser.add_argument(
        "--inventory", type=Path, help="write the message inventory to this directory"
    )
    parser.add_argument("--revision", default="")
    parser.add_argument("--provisional", action="append", default=[])
    args = parser.parse_args()
    if args.inventory:
        summary = inventory(
            args.desktop, args.inventory, args.revision, set(args.provisional)
        )
        print(
            json.dumps(
                {
                    key: len(value) if isinstance(value, list) else value
                    for key, value in summary.items()
                },
                indent=2,
            )
        )
        return 0
    errors = check(args.desktop)
    for error in errors:
        print(error, file=sys.stderr)
    if errors:
        print(f"{len(errors)} desktop i18n problem(s)", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
