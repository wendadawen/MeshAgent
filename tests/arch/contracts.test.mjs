// HTML 预览 CSP、响应头、桥接脚本对拍与 TS scanner 去注释单测。

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { hasRustLintBypass } from "./check.mjs";
import { checkHtmlPreviewCsp, stripJsComments } from "./contracts.mjs";
import { loadTypeScript } from "./frontend.mjs";

const ROOT = process.cwd();
const ts = loadTypeScript(ROOT);

function withPreviewFixture(rsSrc, tsSrc, fn) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-arch-csp-"));
  try {
    if (rsSrc !== null) {
      const rsPath = path.join(root, "crates/connector/src/html_preview.rs");
      fs.mkdirSync(path.dirname(rsPath), { recursive: true });
      fs.writeFileSync(rsPath, rsSrc);
    }
    if (tsSrc !== null) {
      const tsPath = path.join(
        root,
        "clients/ui/src/views/workspace/usePreviewAssets.ts",
      );
      fs.mkdirSync(path.dirname(tsPath), { recursive: true });
      fs.writeFileSync(tsPath, tsSrc);
      const tokSrc = path.join(
        ROOT,
        "clients/ui/src/views/workspace/htmlPreviewTokenizer.ts",
      );
      if (fs.existsSync(tokSrc)) {
        fs.writeFileSync(
          path.join(
            root,
            "clients/ui/src/views/workspace/htmlPreviewTokenizer.ts",
          ),
          fs.readFileSync(tokSrc, "utf8"),
        );
      }
    }
    const fails = [];
    checkHtmlPreviewCsp(root, (rule, msg) => fails.push({ rule, msg }), ts);
    return fn(fails);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

test("stripJsComments 基于 TS scanner 精准保留正则字符类、模板嵌套、属性除号与条件块后正则", () => {
  const src = [
    "const re = /[/*]+/; // trailing",
    "const ext = /^https?:\\/\\//i; /* block */",
    "const tpl = `http://x ${/* inner */ 'ok'} /* keep */`;",
    "const div = a / b; // division",
    "const propDiv = obj.return / 1 + obj.in / 2 + obj.of / 3; // prop-div",
    "if (x) /abc/.test(y); // cond-regex",
    "function f() {} /def/.test(y); // block-regex",
  ].join("\n");
  const out = stripJsComments(ts, src);
  assert.match(out, /\/\[\/\*\]\+\//);
  assert.match(out, /\/\^https\?:\\\/\\\/\/i/);
  assert.match(out, /`http:\/\/x \$\{\s+'ok'\} \/\* keep \*\/`/);
  assert.match(out, /a \/ b;/);
  assert.match(out, /obj\.return \/ 1 \+ obj\.in \/ 2 \+ obj\.of \/ 3;/);
  assert.match(out, /if \(x\) \/abc\/\.test\(y\);/);
  assert.match(out, /\{\} \/def\/\.test\(y\);/);
  assert.doesNotMatch(
    out,
    /trailing|block|inner|division|prop-div|cond-regex|block-regex/,
  );
});

test("checkHtmlPreviewCsp 校验文件缺失、CSP 字符集/悬空分号、frame-ancestors 全等与响应头", () => {
  const baseRs = fs.readFileSync(
    path.join(ROOT, "crates/connector/src/html_preview.rs"),
    "utf8",
  );
  const baseTs = fs.readFileSync(
    path.join(ROOT, "clients/ui/src/views/workspace/usePreviewAssets.ts"),
    "utf8",
  );
  withPreviewFixture(baseRs, baseTs, (fails) => assert.deepEqual(fails, []));
  withPreviewFixture(null, baseTs, (fails) =>
    assert.ok(fails.some((f) => f.msg.includes("html_preview.rs"))),
  );
  withPreviewFixture(baseRs, null, (fails) =>
    assert.ok(fails.some((f) => f.msg.includes("usePreviewAssets.ts"))),
  );

  // 非 0x20 空白、控制字符与连续分号 ;;
  withPreviewFixture(
    baseRs.replaceAll(
      "script-src 'unsafe-inline';",
      "script-src\u00A0'unsafe-inline';",
    ),
    baseTs,
    (fails) => assert.ok(fails.some((f) => f.msg.includes("非 0x20 空白字符"))),
  );
  withPreviewFixture(
    baseRs.replaceAll(
      "script-src 'unsafe-inline';",
      "script-src 'unsafe-inline';;",
    ),
    baseTs,
    (fails) => assert.ok(fails.some((f) => f.msg.includes("连续或悬空分号"))),
  );
  withPreviewFixture(
    baseRs.replaceAll(
      "script-src 'unsafe-inline';",
      "script-src\x0B'unsafe-inline';",
    ),
    baseTs,
    (fails) => assert.ok(fails.some((f) => f.msg.includes("控制字符"))),
  );

  // frame-ancestors 必须集合相等
  withPreviewFixture(
    baseRs.replace("frame-ancestors meshagent://app ", "frame-ancestors "),
    baseTs,
    (fails) =>
      assert.ok(
        fails.some((f) => f.msg.includes("缺少必需宿主源: meshagent://app")),
      ),
  );
  for (const evil of [
    "https://*",
    "http://*",
    "*",
    "'unsafe-eval'",
    "https://evil.example",
  ]) {
    withPreviewFixture(
      baseRs.replace(
        "frame-ancestors meshagent://app",
        `frame-ancestors ${evil} meshagent://app`,
      ),
      baseTs,
      (fails) =>
        assert.ok(fails.some((f) => f.msg.includes("frame-ancestors"))),
    );
  }
  withPreviewFixture(
    baseRs,
    baseTs.replace(
      "object-src 'none';",
      "object-src 'none'; frame-ancestors *;",
    ),
    (fails) =>
      assert.ok(fails.some((f) => f.msg.includes("禁止声明 frame-ancestors"))),
  );

  // script-src、协议、缺失必需指令、未知指令
  for (const bad of ["blob:", "data:", "'unsafe-eval'"]) {
    withPreviewFixture(
      baseRs.replaceAll(
        "script-src 'unsafe-inline';",
        `script-src 'unsafe-inline' ${bad};`,
      ),
      baseTs.replace(
        "script-src 'unsafe-inline';",
        `script-src 'unsafe-inline' ${bad};`,
      ),
      (fails) => assert.ok(fails.some((f) => f.msg.includes("script-src"))),
    );
  }
  for (const proto of [
    "wss://evil.example",
    "ws://a",
    "ftp://a",
    "file:///etc/passwd",
    "meshagent://app",
    "meshpreview://localhost",
  ]) {
    withPreviewFixture(
      baseRs.replaceAll(
        "connect-src data: blob:;",
        `connect-src data: blob: ${proto};`,
      ),
      baseTs.replace(
        "connect-src data: blob:;",
        `connect-src data: blob: ${proto};`,
      ),
      (fails) => assert.ok(fails.some((f) => f.msg.includes(proto))),
    );
  }
  withPreviewFixture(
    baseRs.replaceAll("object-src 'none'; ", ""),
    baseTs.replace("object-src 'none';", ""),
    (fails) =>
      assert.ok(
        fails.some((f) => f.msg.includes("缺少必需指令 object-src 'none'")),
      ),
  );
  withPreviewFixture(
    baseRs.replaceAll(
      "object-src 'none';",
      "object-src 'none'; navigate-to 'none';",
    ),
    baseTs.replace(
      "object-src 'none';",
      "object-src 'none'; navigate-to 'none';",
    ),
    (fails) =>
      assert.ok(
        fails.some((f) => f.msg.includes("未知或多余指令: navigate-to")),
      ),
  );

  // build_http_preview_response 分支缺失 csp、局部遮蔽、*csp=/use 导入与混淆 eval
  withPreviewFixture(
    baseRs.replace("csp: Some(HTML_PREVIEW_CSP),", "csp: None,"),
    baseTs,
    (f) =>
      assert.ok(f.some((x) => x.msg.includes("build_http_preview_response"))),
  );
  withPreviewFixture(
    baseRs.replace(
      'let is_get = method == "GET";',
      'let is_get = method == "GET"; const HTML_PREVIEW_CSP: &str = "default-src *";',
    ),
    baseTs,
    (f) =>
      assert.ok(f.some((x) => x.msg.includes("局部遮蔽 HTML_PREVIEW_CSP"))),
  );
  withPreviewFixture(
    baseRs.replace(
      'let is_get = method == "GET";',
      'let is_get = method == "GET"; *csp = None;',
    ),
    baseTs,
    (f) => assert.ok(f.some((x) => x.msg.includes("改写 .csp 或 *csp 字段"))),
  );
  withPreviewFixture(
    baseRs.replace(
      "use serde::Serialize;",
      "use serde::Serialize;\nuse other::HTML_PREVIEW_CSP;",
    ),
    baseTs,
    (f) =>
      assert.ok(
        f.some((x) => x.msg.includes("禁止 use 导入外部 HTML_PREVIEW_CSP")),
      ),
  );
  withPreviewFixture(
    baseRs,
    baseTs.replace(
      '"})();</script>"',
      '"})();</script><script>eval(1)</script>"',
    ),
    (f) =>
      assert.ok(
        f.some((x) =>
          x.msg.includes("unsafe-eval / unsafe-hashes / eval / Function"),
        ),
      ),
  );
  withPreviewFixture(
    baseRs,
    baseTs.replace(
      '"})();</script>"',
      '"})();</script>","<script>\\x65val(1)</script>"',
    ),
    (f) => assert.ok(f.some((x) => x.msg.includes("eval"))),
  );
  // 注释伪造常量、死字符串伪造守卫与 clippy::unimplemented 拦截
  withPreviewFixture(
    baseRs.replace(
      "#[cfg(not(debug_assertions))]\nconst HTML_PREVIEW_CSP: &str =",
      "// #[cfg(not(debug_assertions))]\n// const HTML_PREVIEW_CSP: &str =",
    ),
    baseTs,
    (f) => assert.ok(f.some((x) => x.msg.includes("无法唯一解析"))),
  );
  withPreviewFixture(
    baseRs.replace('r##"if(port)return;"##,', 'r##""if(port)return;";"##,'),
    baseTs,
    (f) =>
      assert.ok(
        f.some(
          (x) =>
            x.msg.includes("html_preview.rs") &&
            x.msg.includes("if(port)return;"),
        ),
      ),
  );
  withPreviewFixture(
    baseRs.replace(
      'r##"if(port)return;"##,',
      '// r##"if(port)return;"##\n    r##"/* if(port)return; */"##,',
    ),
    baseTs,
    (f) =>
      assert.ok(
        f.some(
          (x) =>
            x.msg.includes("html_preview.rs") &&
            x.msg.includes("if(port)return;"),
        ),
      ),
  );
  withPreviewFixture(
    baseRs.replace(
      'd.type==="mesh-preview-init-port"',
      'd.type==="mesh-preview-removed"',
    ),
    baseTs,
    (f) =>
      assert.ok(f.some((x) => x.msg.includes("MessageChannel 初始化握手"))),
  );
  withPreviewFixture(
    baseRs,
    baseTs.replace(
      "var d=document.documentElement;if(!d)return;",
      "var d=document.documentElement;",
    ),
    (f) =>
      assert.ok(f.some((x) => x.msg.includes("applyTheme 的 if(!d)return;"))),
  );
  withPreviewFixture(
    baseRs.replace(
      'if bytes[pos..].starts_with(b"<!") && match_doctype(bytes, pos).is_none() {',
      '// if bytes[pos..].starts_with(b"<!") && match_doctype(bytes, pos).is_none() {\n        if false {',
    ),
    baseTs,
    (f) => assert.ok(f.some((x) => x.msg.includes("skip_ws_and_comments"))),
  );
  withPreviewFixture(
    baseRs,
    baseTs.replace(
      'if (html.startsWith("<!", pos) && matchDoctype(html, pos) === null) {',
      '"if (html.startsWith(\\"<!\\", pos) && matchDoctype(html, pos) === null)";\n      if (false) {',
    ),
    (f) => assert.ok(f.some((x) => x.msg.includes("skipWsAndComments"))),
  );
  assert.equal(hasRustLintBypass("#[allow(clippy::unimplemented)]"), true);
});
