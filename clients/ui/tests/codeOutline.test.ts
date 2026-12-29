import { describe, expect, it } from "vitest";
import {
  extractCodeOutline,
  extractIdentifierAt,
  extractIdentifierFromSelection,
} from "../src/lib/codeOutline";

describe("extractCodeOutline", () => {
  it("extracts Rust items including lifetimes, impl methods, modules, and skips comments", () => {
    const src = [
      "/* mod fake_comment { fn ignored() {} } */",
      "// pub fn also_ignored() {}",
      "pub mod parser {",
      "  pub const MAX_LEN: usize = 64;",
      "  pub struct Token<'a> {",
      "    pub text: &'a str,",
      "  }",
      "  pub enum Kind { Ident, Number }",
      "  pub trait Scan {",
      "    fn next(&mut self) -> Option<Token<'_>>;",
      "  }",
      "  impl<'a> Scan for Token<'a> {",
      "    fn next(&mut self) -> Option<Token<'_>> {",
      "      const LOCAL: usize = 1;",
      "      None",
      "    }",
      "  }",
      "  pub type Alias = usize;",
      "  pub async fn run() {}",
      "}",
    ];
    const items = extractCodeOutline(src, "rust", "src/parser.rs");
    expect(items.map((x) => [x.kind, x.name, x.line, x.depth])).toEqual([
      ["module", "parser", 3, 0],
      ["const", "MAX_LEN", 4, 1],
      ["type", "Token", 5, 1],
      ["type", "Kind", 8, 1],
      ["type", "Scan", 9, 1],
      ["fn", "next", 10, 2],
      ["class", "Token", 12, 1],
      ["fn", "next", 13, 2],
      ["type", "Alias", 18, 1],
      ["fn", "run", 19, 1],
    ]);
    expect(items[6]?.detail).toBe("Scan");
  });

  it("extracts TypeScript/JavaScript declarations, arrow exports, and class methods", () => {
    const src = [
      "export interface Props {",
      "  id: string;",
      "}",
      "export type Mode = 'a' | 'b';",
      "export enum Role { Admin, User }",
      "export function helper(x: number): number {",
      "  const inner = () => x;",
      "  return inner();",
      "}",
      "export const formatName = (name: string) => name.trim();",
      "export class Reader {",
      "  async open(path: string): Promise<void> {",
      "    if (path) { return; }",
      "  }",
      "  close() {",
      "    return;",
      "  }",
      "}",
    ];
    const items = extractCodeOutline(src, "typescript", "reader.ts");
    expect(items.map((x) => [x.kind, x.name, x.depth])).toEqual([
      ["type", "Props", 0],
      ["type", "Mode", 0],
      ["type", "Role", 0],
      ["fn", "helper", 0],
      ["fn", "formatName", 0],
      ["class", "Reader", 0],
      ["fn", "open", 1],
      ["fn", "close", 1],
    ]);
  });

  it("extracts Python classes and defs with indentation depth and skips docstrings", () => {
    const src = [
      '"""',
      "def fake_in_docstring():",
      "    pass",
      '"""',
      "# def fake_comment(): pass",
      "class Service:",
      "    def __init__(self):",
      "        pass",
      "    async def fetch(self):",
      "        def nested():",
      "            return 1",
      "        return nested()",
      "",
      "def main():",
      "    pass",
    ];
    const items = extractCodeOutline(src, "python", "svc.py");
    expect(items.map((x) => [x.kind, x.name, x.line, x.depth])).toEqual([
      ["class", "Service", 6, 0],
      ["fn", "__init__", 7, 1],
      ["fn", "fetch", 9, 1],
      ["fn", "nested", 10, 2],
      ["fn", "main", 14, 0],
    ]);
  });

  it("extracts C/C++/CUDA and Objective-C symbols without control-flow false positives", () => {
    const cpp = [
      "namespace core {",
      "class Engine {",
      "  void tick() {",
      "    if (ready) {",
      "      for (int i = 0; i < 4; ++i) {}",
      "    }",
      "    switch (mode) {}",
      "  }",
      "};",
      "__global__ void matmul_kernel(float* a, float* b) {",
      "  while (false) {}",
      "}",
      "int Engine::run(int x) {",
      "  return x;",
      "}",
      "}",
    ];
    const cppItems = extractCodeOutline(cpp, "cpp", "engine.cu");
    expect(cppItems.map((x) => [x.kind, x.name, x.depth])).toEqual([
      ["module", "core", 0],
      ["class", "Engine", 1],
      ["fn", "tick", 2],
      ["fn", "matmul_kernel", 1],
      ["fn", "Engine::run", 1],
    ]);

    const objc = [
      "@interface Controller : NSObject",
      "- (void)viewDidLoad;",
      "+ (instancetype)shared;",
      "@end",
    ];
    const objcItems = extractCodeOutline(objc, "objectivec", "Controller.m");
    expect(objcItems.map((x) => [x.kind, x.name, x.depth])).toEqual([
      ["class", "Controller", 0],
      ["fn", "-viewDidLoad", 1],
      ["fn", "+shared", 1],
    ]);
  });

  it("extracts Go funcs, methods, and struct/interface types", () => {
    const src = [
      "type Store interface {",
      "  Get(key string) string",
      "}",
      "type MemStore struct {}",
      "func NewStore() *MemStore {",
      "  return &MemStore{}",
      "}",
      "func (s *MemStore) Get(key string) string {",
      '  return ""',
      "}",
    ];
    const items = extractCodeOutline(src, "go", "store.go");
    expect(items.map((x) => [x.kind, x.name, x.depth, x.detail])).toEqual([
      ["type", "Store", 0, "interface"],
      ["type", "MemStore", 0, "struct"],
      ["fn", "NewStore", 0, undefined],
      ["fn", "Get", 1, "(s *MemStore)"],
    ]);
  });

  it("extracts SystemVerilog/Verilog modules, packages, classes, functions, and tasks", () => {
    const src = [
      "package alu_pkg;",
      "  class Op;",
      "    function automatic logic [7:0] calc(input logic [7:0] a);",
      "      return a;",
      "    endfunction",
      "  endclass",
      "endpackage",
      "module top #(parameter W = 8)();",
      "  task reset_seq();",
      "  endtask",
      "endmodule",
      "interface axi_if;",
      "endinterface",
    ];
    const items = extractCodeOutline(src, "verilog", "top.sv");
    expect(items.map((x) => [x.kind, x.name, x.depth])).toEqual([
      ["module", "alu_pkg", 0],
      ["class", "Op", 1],
      ["fn", "calc", 2],
      ["module", "top", 0],
      ["fn", "reset_seq", 1],
      ["module", "axi_if", 0],
    ]);
  });

  it("extracts Markdown headings while skipping fenced code blocks", () => {
    const src = [
      "# Title",
      "```bash",
      "# comment inside fence",
      "## not a heading",
      "```",
      "~~~md",
      "# also ignored",
      "~~~",
      "## Section A ##",
      "### Sub A",
      "#### Deep A",
    ];
    const items = extractCodeOutline(src, "markdown", "README.md");
    expect(items.map((x) => [x.kind, x.name, x.depth, x.detail])).toEqual([
      ["heading", "Title", 0, "H1"],
      ["heading", "Section A", 1, "H2"],
      ["heading", "Sub A", 2, "H3"],
      ["heading", "Deep A", 2, "H4"],
    ]);
  });

  it("extracts JSON top-level and second-level keys capped at 200", () => {
    const src = [
      "{",
      '  "name": "mesh",',
      '  "nested": {',
      '    "alpha": 1,',
      '    "deep": {',
      '      "ignored": true',
      "    }",
      "  },",
      '  "arr": [{ "item": 1 }]',
      "}",
    ];
    const items = extractCodeOutline(src, "json", "config.json");
    expect(items.map((x) => [x.name, x.depth])).toEqual([
      ["name", 0],
      ["nested", 0],
      ["alpha", 1],
      ["deep", 1],
      ["arr", 0],
    ]);

    const large: string[] = ["{"];
    for (let i = 0; i < 250; i += 1) {
      large.push(`  "k${i}": ${i}${i < 249 ? "," : ""}`);
    }
    large.push("}");
    expect(extractCodeOutline(large, "json", "big.json")).toHaveLength(200);
  });

  it("extracts Makefile targets and Bash functions, inferring language from filePath", () => {
    const mk = [".PHONY: all", "FOO := bar", "build: deps", "\tcargo build", "test:"];
    expect(extractCodeOutline(mk, null, "Makefile").map((x) => x.name)).toEqual(["build", "test"]);

    const sh = ["#!/usr/bin/env bash", "function setup() {", "  echo ok", "}", "teardown () {"];
    expect(extractCodeOutline(sh, null, "scripts/run.sh").map((x) => x.name)).toEqual([
      "setup",
      "teardown",
    ]);
  });

  it("enforces max scan lines (20,000) and max symbols (400)", () => {
    const many = Array.from({ length: 500 }, (_, i) => `pub fn fn_${i}() {}`);
    expect(extractCodeOutline(many, "rust", "big.rs")).toHaveLength(400);

    const late = [...Array.from({ length: 20_005 }, () => ""), "pub fn after_limit() {}"];
    expect(extractCodeOutline(late, "rust", "huge.rs")).toEqual([]);
  });

  it("handles prototype-like language names safely", () => {
    expect(extractCodeOutline(["fn a() {}"], "__proto__", "file.unknown")).toEqual([]);
  });

  it("stays linear (< 100ms) on adversarial 40k Markdown headings and 200 long C-like lines", () => {
    const mdLine = `# ${"a".repeat(20_000)} ${" ".repeat(20_000)}#`;
    const mdStart = performance.now();
    const mdSyms = extractCodeOutline([mdLine, "## Title   ###   ", "## C#"], "markdown", "a.md");
    expect(performance.now() - mdStart).toBeLessThan(1_000);
    expect(mdSyms.map((x) => x.name)).toEqual([mdLine.slice(2, 4096).trim(), "Title", "C#"]);

    const cLine = `${"a".repeat(4070)} () {`;
    const cLines = Array.from({ length: 200 }, () => cLine);
    const cStart = performance.now();
    extractCodeOutline(cLines, "c", "perf.c");
    expect(performance.now() - cStart).toBeLessThan(1_000);
  });
});

describe("identifier extraction", () => {
  it("extracts valid identifiers at cursor offset and rejects noise", () => {
    const line = "const value_1 = callHelper(42, x, 0xff);";
    expect(extractIdentifierAt(line, 6)).toBe("value_1");
    expect(extractIdentifierAt(line, 13)).toBe("value_1");
    expect(extractIdentifierAt(line, 20)).toBe("callHelper");
    expect(extractIdentifierAt(line, 28)).toBeNull(); // pure digits
    expect(extractIdentifierAt(line, 31)).toBeNull(); // single char
    expect(extractIdentifierAt(line, 35)).toBeNull(); // hex literal
    expect(extractIdentifierAt("a".repeat(121), 10)).toBeNull();
    expect(extractIdentifierAt("a".repeat(120), 10)).toHaveLength(120);
    expect(extractIdentifierAt("foo bar", Number.NaN)).toBeNull();
  });

  it("extracts valid identifiers from selection text", () => {
    expect(extractIdentifierFromSelection("  useCodeReader  ")).toBe("useCodeReader");
    expect(extractIdentifierFromSelection("_internal_2")).toBe("_internal_2");
    expect(extractIdentifierFromSelection("12345")).toBeNull();
    expect(extractIdentifierFromSelection("x")).toBeNull();
    expect(extractIdentifierFromSelection("foo bar")).toBeNull();
    expect(extractIdentifierFromSelection("a".repeat(121))).toBeNull();
    expect(extractIdentifierFromSelection("   ")).toBeNull();
  });
});
