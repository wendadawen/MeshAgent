import assert from "node:assert/strict";
import http from "node:http";
import { once } from "node:events";
import test from "node:test";
import { viteArgs, waitHttpReady } from "./dev.mjs";

test("开发服探活拒绝错误响应，监听和加载共用回环地址", async (t) => {
  const server = http.createServer((_req, res) => {
    res.writeHead(503);
    res.end();
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => server.close());
  const url = new URL("http://127.0.0.1:" + server.address().port);
  assert.deepEqual(viteArgs(url).slice(-4), [
    "--host",
    url.hostname,
    "--port",
    url.port,
  ]);
  assert.equal(viteArgs().at(-3), "127.0.0.1");
  await assert.rejects(waitHttpReady(url, 0), /503/);
});
