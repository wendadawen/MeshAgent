import react from "@vitejs/plugin-react";
import { cpSync, createReadStream, mkdirSync, realpathSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { basename, dirname, extname, isAbsolute, join, resolve, sep } from "node:path";
import { defineConfig } from "vite";

// PDF 字体、CMap 与解码器随应用离线打包，移动端不依赖 CDN；
// 通过 closeBundle 直接复制而非经 Rollup 逐个 emitFile，跳过 170+ 静态资产的打包管线开销。
const pdfResources = ["cmaps", "standard_fonts", "wasm", "iccs"];
const pdfWasmKeep = new Set([
  "jbig2.wasm",
  "openjpeg.wasm",
  "qcms_bg.wasm",
  "LICENSE_JBIG2",
  "LICENSE_PDFJS_JBIG2",
  "LICENSE_OPENJPEG",
  "LICENSE_PDFJS_OPENJPEG",
  "LICENSE_QCMS",
  "LICENSE_PDFJS_QCMS",
]);
const pdfDevPrefixes = ["/node_modules/pdfjs-dist/", "/pdfjs/"];
const pdfAssetMime: Record<string, string> = {
  ".wasm": "application/wasm",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".ttf": "font/ttf",
};
const require = createRequire(import.meta.url);
const pdfRoot = dirname(require.resolve("pdfjs-dist/package.json"));

// MeshAgent 共享前端构建配置（直接打包即网页版，桌面与移动端原生壳直接内嵌本产物）
export default defineConfig(() => {
  let isBuild = false;
  let resolvedOutDir = "";
  return {
    plugins: [
      react(),
      {
        // 现代桌面/移动 WebView 均原生支持 woff2，剔除字体样式中兼容 IE 的 .woff/.ttf 回退声明，
        // 直接从构建产物与双端安装包中省去 ~1.27 MB 冗余字体文件。
        name: "mesh-woff2-only-fonts",
        enforce: "pre",
        transform(code, id) {
          if (!id.endsWith(".css")) return null;
          if (!id.includes("katex") && !id.includes("@fontsource")) return null;
          const fallbackFontItem =
            String.raw`url\(\s*(?:"[^"]*\.(?:woff|ttf)(?:[?#][^"]*)?"|'[^']*\.(?:woff|ttf)(?:[?#][^']*)?'|[^)"'\s]+\.(?:woff|ttf)(?:[?#][^)"'\s]*)?)\s*\)\s*format\(\s*["'](?:woff|truetype)["']\s*\)`;
          const leadingRe = new RegExp(`${fallbackFontItem}\\s*,\\s*`, "gi");
          const trailingRe = new RegExp(`,\\s*${fallbackFontItem}`, "gi");
          const cleaned = code.replace(leadingRe, "").replace(trailingRe, "");
          return cleaned === code ? null : { code: cleaned, map: null };
        },
      },
      {
        name: "mesh-pdf-assets",
        configResolved(config) {
          isBuild = config.command === "build";
          resolvedOutDir = isAbsolute(config.build.outDir)
            ? config.build.outDir
            : resolve(config.root, config.build.outDir);
        },
        configureServer(server) {
          // 开发态 npm workspace 将 pdfjs-dist 提升至上层 node_modules，显式提供静态资源消除 404。
          server.middlewares.use((req, res, next) => {
            if (req.method !== "GET" && req.method !== "HEAD") return next();
            const rawUrl = req.url?.split("?", 1)[0];
            if (!rawUrl) return next();
            const prefix = pdfDevPrefixes.find((p) => rawUrl.startsWith(p));
            if (!prefix) return next();
            let relPath: string;
            try {
              relPath = decodeURIComponent(rawUrl.slice(prefix.length));
            } catch {
              return next();
            }
            if (relPath.includes("\0")) {
              res.statusCode = 403;
              res.end();
              return;
            }
            const slash = relPath.indexOf("/");
            if (slash <= 0) return next();
            const dir = relPath.slice(0, slash);
            if (!pdfResources.includes(dir)) return next();
            const dirRoot = resolve(pdfRoot, dir);
            const target = resolve(dirRoot, relPath.slice(slash + 1));
            if (!target.startsWith(`${dirRoot}${sep}`)) {
              res.statusCode = 403;
              res.end();
              return;
            }
            let realDirRoot: string;
            let realTarget: string;
            try {
              realDirRoot = realpathSync(dirRoot);
              realTarget = realpathSync(target);
            } catch {
              res.statusCode = 404;
              res.end();
              return;
            }
            if (!realTarget.startsWith(`${realDirRoot}${sep}`)) {
              res.statusCode = 403;
              res.end();
              return;
            }
            let stat;
            try {
              stat = statSync(realTarget);
            } catch {
              res.statusCode = 404;
              res.end();
              return;
            }
            if (!stat.isFile()) {
              res.statusCode = 404;
              res.end();
              return;
            }
            res.statusCode = 200;
            res.setHeader(
              "Content-Type",
              pdfAssetMime[extname(realTarget).toLowerCase()] ?? "application/octet-stream",
            );
            res.setHeader("Content-Length", String(stat.size));
            if (req.method === "HEAD") {
              res.end();
              return;
            }
            createReadStream(realTarget)
              .on("error", () => {
                if (!res.headersSent) res.statusCode = 500;
                res.end();
              })
              .pipe(res);
          });
        },
        closeBundle(error?: Error) {
          // 仅在正式构建成功时复制离线资源，避免构建失败或开发服务关闭后写入残留文件。
          if (!isBuild || error || !resolvedOutDir) return;
          const destBase = join(resolvedOutDir, "pdfjs");
          mkdirSync(destBase, { recursive: true });
          for (const directory of pdfResources) {
            const srcDir = join(pdfRoot, directory);
            cpSync(srcDir, join(destBase, directory), {
              recursive: true,
              filter:
                directory === "wasm"
                  ? (src) => src === srcDir || pdfWasmKeep.has(basename(src))
                  : undefined,
            });
          }
        },
      },
    ],
    server: {
      port: 1420,
      strictPort: true,
    },
    worker: { format: "es" },
    build: {
      outDir: "dist",
      emptyOutDir: true,
      // 跳过对静态资源与大体积分包的重复 gzip 体积统计，缩短每次前端打包耗时
      reportCompressedSize: false,
      rollupOptions: {
        output: {
          // 将大体积第三方依赖拆为独立分包，利于浏览器缓存并避免主包过大
          manualChunks(id) {
            if (!id.includes("node_modules")) return undefined;
            if (id.includes("katex") && !id.includes("rehype-katex")) {
              return "katex";
            }
            if (
              id.includes("highlight.js") ||
              id.includes("lowlight") ||
              id.includes("rehype-highlight")
            ) {
              return "highlight";
            }
            if (
              id.includes("react-markdown") ||
              id.includes("remark-") ||
              id.includes("rehype-") ||
              id.includes("micromark") ||
              id.includes("mdast-") ||
              id.includes("hast-") ||
              id.includes("unist-") ||
              id.includes("vfile")
            ) {
              return "markdown";
            }
            if (
              id.includes("/react/") ||
              id.includes("/react-dom/") ||
              id.includes("/scheduler/")
            ) {
              return "react";
            }
            return undefined;
          },
        },
      },
    },
  };
});
