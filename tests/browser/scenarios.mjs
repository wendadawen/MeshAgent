import { scrolling, box, anchor, paint, readUp, bottom, slide, swipe, steady } from "./scroll.mjs";
import assert from "node:assert/strict";
import { run } from "./harness.mjs";
const row = (p, title) => p.locator(`[data-session-id][title="${title}"]`);
const composer = (p) => p.getByPlaceholder("发消息给 Mock");
const entries = (p) => p.locator("[data-entry-key]");
const button = (p, name) => p.getByRole("button", { name, exact: true });
const turn = (p) => entries(p).last();
async function open(p, title) {
  await row(p, title).locator("[data-row-main]").click();
  await composer(p).waitFor();
}
async function send(p, message) {
  await composer(p).fill(message);
  await button(p, "发送").click();
}
async function reconnect(d, gate, offline) {
  const lost = d.wait("reconnecting");
  gate.cut();
  await lost;
  await offline?.();
  const ready = Promise.all([d.wait("connected"), d.wait("set_focus"), d.wait("get_session")]);
  gate.online = true;
  await ready;
  await paint(d.page);
}
async function network(d, m, gate) {
  const p = d.page;
  await open(p, "网络恢复");
  const message = "[steps]首段|[ask_question]|离线段|[need_approval]|末段";
  await send(p, message);
  await turn(p).getByText("首段", { exact: true }).waitFor();
  await composer(p).fill("保留未发草稿");
  await reconnect(d, gate, async () => {
    const {
      questions: [q],
    } = await m.command({ type: "list_pending" });
    const requested = m.wait("approval_requested");
    await m.command({
      type: "respond_question",
      session_id: q.session_id,
      question_id: q.id,
      answer: [{ item_id: q.items[0].id, option_ids: [], text: "离线确认" }],
    });
    await requested;
  });
  await button(p, "允许执行").waitFor();
  assert.equal(await composer(p).inputValue(), "保留未发草稿");
  await button(p, "允许执行").click();
  await button(p, "发送").waitFor();
  await turn(p)
    .getByRole("button", { name: /查看执行过程/ })
    .click();
  const texts = await entries(p).allInnerTexts();
  assert.equal(texts.length, 2);
  assert.equal(texts[0].split(message).length, 2);
  assert.deepEqual(texts[1].match(/首段|离线段|末段/g), ["首段", "离线段", "末段"]);
  assert.match(texts[1], /已收到回答：离线确认离线段[\s\S]*已允许末段/);
  assert.equal(await composer(p).inputValue(), "保留未发草稿");
}
async function child(d, gate) {
  const p = d.page;
  await open(p, "协作主会话");
  await p.locator("[data-collab-child]").getByText("协作子会话", { exact: true }).first().click();
  await turn(p).getByText("子会话历史", { exact: true }).waitFor();
  await send(p, "子会话任务 [slow]");
  await turn(p)
    .getByText(/model=mock-fast/)
    .waitFor();
  const draft = "子会话草稿仍在";
  await composer(p).fill(draft);
  await reconnect(d, gate);
  await turn(p)
    .getByText(/model=mock-fast/)
    .waitFor();
  assert.equal(await composer(p).inputValue(), draft);
  // 忙碌时只有一个按钮：有字是发送，清空后才是停止。
  await composer(p).fill("");
  await button(p, "停止当前执行").click();
  await button(p, "发送").waitFor();
}
async function sync(d, m) {
  const name = "双端同步";
  const a = d.page,
    b = m.page;
  const pages = [a, b];
  const id = await row(b, name).getAttribute("data-session-id");
  await m.command({
    type: "send_message",
    session_id: id,
    text: "在列表时完成",
    images: [],
    steer: false,
  });
  const attention = (state) =>
    Promise.all(
      pages.map((p) =>
        row(p, name)
          .and(p.locator(`[data-attention="${state}"]`))
          .waitFor(),
      ),
    );
  await attention("unread");
  await open(a, name);
  await attention("idle");
  await row(a, name).hover();
  await row(a, name).getByTitle("置顶", { exact: true }).click();
  for (const p of pages) await p.locator(`[data-pin-id="${id}"]`).waitFor();
  await open(b, name);
  await send(a, "[steps]同步首段|[ask_question]|同步次段|[need_approval]|双端结束");
  const both = async (re) => Promise.all(pages.map((p) => turn(p).getByText(re).waitFor()));
  await both(/^同步首段$/);
  await button(b, "方案A").click();
  await both(/已收到回答：方案A同步次段/);
  for (const p of pages) await button(p, "允许执行").waitFor();
  await button(a, "允许执行").click();
  for (const p of pages) await button(p, "允许执行").waitFor({ state: "detached", timeout: 1500 });
  await both(/已允许双端结束/);
  await button(b, "返回").click();
}
async function navigate(m) {
  const p = m.page;
  await p.getByRole("button", { name: /^更多 \(/ }).click();
  const list = await box(row(p, "长对话"));
  await list.evaluate((el) => (el.scrollTop = el.scrollHeight * 0.58));
  const item = row(p, "文件导航");
  await item.scrollIntoViewIfNeeded();
  await paint(p);
  const y = (await item.boundingBox()).y;
  const pos = await list.evaluate((e) => e.scrollTop);
  assert.ok(pos > 0);
  await item.locator("[data-row-main]").click();
  const chat = await box(p.getByText(/^历史回答 032/));
  const before = await readUp(p, chat);
  await p.getByTitle("展开工作区").click();
  await p.getByRole("tab", { name: "文件", exact: true }).click();
  await p.getByText("sample.txt", { exact: true }).first().click();
  await p
    .getByText(/打开了真实文件/)
    .first()
    .waitFor();
  // 打开文件后标签行让位，整屏只剩文件自己的一个返回。
  const backs = p.locator("aside").getByRole("button", { name: /^返回/ });
  assert.equal(await backs.count(), 1);
  await p.getByTitle("返回文件树").click();
  await p.getByText("sample.txt", { exact: true }).first().waitFor();
  await p.locator("aside").getByRole("button", { name: "返回", exact: true }).click();
  await composer(p).waitFor();
  await paint(p);
  assert.deepEqual(await anchor(chat), before);
  await p.locator("header").getByRole("button", { name: "返回", exact: true }).click();
  await item.waitFor();
  await paint(p);
  assert.equal((await item.boundingBox()).y, y);
  assert.equal(await list.evaluate((e) => e.scrollTop), pos);
}
async function resume(d) {
  const p = d.page;
  await open(p, "长对话");
  await p.getByTitle("展开工作区").click();
  await p.getByText("sample.txt", { exact: true }).first().click();
  const code = await box(p.locator('[data-code-line="1"]'));
  await code.evaluate((e) => (e.scrollTop = 1900));
  await paint(p);
  await open(p, "双端同步");
  await p.locator("[data-code-line]").first().waitFor({ state: "detached" });
  await open(p, "长对话");
  const back = await box(p.locator("[data-code-line]").first());
  await paint(p);
  assert.equal(await back.evaluate((e) => e.scrollTop), 1900);
  await p.getByTitle("收起工作区").click();
}
// 24000 行、超过 1 MiB：直接看能滑到最后一行，看提交差异停在改动处且上下都是全文。
async function wholeFile(link, title, back) {
  const p = link.page;
  const aside = p.locator("aside[data-workspace-panel]");
  await open(p, title);
  await p.getByTitle("展开工作区").click();
  if (!back) await aside.getByTitle("返回文件树").click();
  await aside.getByText("big.txt", { exact: true }).first().click();
  const code = await box(aside.locator('[data-code-line="1"]'));
  const end = aside.locator('[data-code-line="24000"]');
  for (let i = 0; i < 200 && !(await end.count()); i += 1) {
    await code.evaluate((e) => (e.scrollTop = e.scrollHeight));
    await paint(p);
  }
  assert.match(await end.innerText(), /第 24000 行/);
  await aside.getByTitle("返回文件树").click();

  await aside.getByRole("tab", { name: "Git", exact: true }).click();
  await aside.getByRole("button", { name: /改中间一行/ }).click();
  await aside.locator("[data-commit-files]").getByText("big.txt").click();
  const change = aside.getByText("+改之后", { exact: true });
  await change.waitFor();
  const diff = await box(change);
  await aside.getByText(/^ ?第 12020 行/).waitFor();
  await paint(p);
  // 停在改动处：改动在上半屏，下面接着就是后文。
  const at = await change.evaluate((e) => e.getBoundingClientRect().top);
  assert.ok(at > 0 && at < 410, `改动行位置 ${at}`);
  await diff.evaluate((e) => (e.scrollTop = 0));
  await aside.getByText(/^ ?第 1 行/).waitFor();
  await diff.evaluate((e) => (e.scrollTop = e.scrollHeight));
  await aside.getByText(/^ ?第 24000 行/).waitFor();
  await aside.getByTitle("返回", { exact: true }).last().click();
  await aside.getByRole("tab", { name: "文件", exact: true }).click();
  if (back) {
    await aside.getByRole("button", { name: "返回", exact: true }).click();
    await p.locator("header").getByRole("button", { name: "返回", exact: true }).click();
  } else await p.getByTitle("收起工作区").click();
}
async function decisions(d) {
  const p = d.page;
  await p.getByRole("button", { name: /^更多 \(/ }).click();
  await open(p, "交互决策");
  await send(p, "[steps][ask_question]|等待授权|[need_approval]|已继续");
  await button(p, "方案B").click();
  await button(p, "方案B").waitFor({ state: "detached", timeout: 1500 });
  await turn(p)
    .getByText(/已收到回答：方案B等待授权/)
    .waitFor();
  await button(p, "允许执行").click();
  await button(p, "允许执行").waitFor({ state: "detached", timeout: 1500 });
  await turn(p)
    .getByText(/已允许已继续/)
    .waitFor();
  await button(p, "发送").waitFor();
}
async function touchScroll(m) {
  const p = m.page;
  // 会话列表是虚拟的，上一场景把它滚到了后面。
  const list = await box(p.locator("[data-session-id]").first());
  await list.evaluate((e) => (e.scrollTop = 0));
  await open(p, "长对话");
  await p.getByText(/^全部结束/).waitFor();
  const el = await box(p.getByText(/^全部结束/));
  await bottom(p, el);
  // 从底部连续上滑，途中虚拟窗口会换挂消息。
  for (let i = 0; i < 6; i++) await swipe(p, el);
  // 甩到离加载线不远处，再滑一次：手指还按着时，更早的历史插到上方。
  const release = m.hold("get_session_history");
  await el.evaluate((e) => (e.scrollTop = e.clientHeight * 1.5 + 100));
  await paint(p);
  const height = await el.evaluate((e) => e.scrollHeight);
  await swipe(p, el, async () => {
    await p.getByText("加载更早消息…").waitFor({ state: "attached" });
    release();
    await p.getByText("加载更早消息…").waitFor({ state: "detached" });
    await paint(p);
  });
  assert.ok((await el.evaluate((e) => e.scrollHeight)) > height);
  return el;
}
async function sendWhileReading(m, el) {
  const p = m.page;
  const before = await anchor(el);
  const finished = m.wait("turn_finished");
  await send(p, "上翻时发的消息");
  await finished;
  await button(p, "发送").waitFor();
  await paint(p);
  await steady(el, before);
  await p.getByRole("button", { name: /回到底部|查看新消息/ }).click();
  await bottom(p, el);
  await turn(p)
    .getByText(/model=mock-fast.*上翻时发的消息/)
    .waitFor();
  await p.locator("header").getByRole("button", { name: "返回", exact: true }).click();
}
// 手机横滑：跟手切页、半途反悔、快甩、行操作；从首页开始，回到首页。
async function gestures(m) {
  const p = m.page;
  const at = (view) => p.locator(`[data-view="${view}"]:not([data-swipe])`).waitFor();
  const list = await box(p.locator("[data-session-id]").first());
  await list.evaluate((e) => (e.scrollTop = 0));
  await open(p, "文件导航");
  await at("chat");
  await slide(p, 60, 130);
  await at("chat");
  await slide(p, 60, 340, {
    // 手指还按着，底下的首页必须已经露出来，不能等切页动画的延迟。
    halfway: async () => {
      await paint(p);
      const side = await p
        .locator("aside")
        .first()
        .evaluate((e) => getComputedStyle(e).visibility);
      assert.equal(side, "visible");
    },
  });
  await at("list");
  await open(p, "文件导航");
  await slide(p, 60, 135, { gap: 0.01 });
  await at("list");
  await open(p, "文件导航");
  await slide(p, 340, 60);
  await at("panel");
  await slide(p, 60, 340);
  await at("chat");
  await slide(p, 60, 340);
  await at("list");

  const target = row(p, "文件导航");
  const spot = await target.boundingBox();
  const y = spot.y + spot.height / 2;
  await slide(p, 300, 170, { y });
  const pin = target.getByRole("button", { name: "置顶", exact: true });
  await pin.waitFor();
  // 露出时点别的行只是收起，不会误进会话。
  await p.locator('[data-session-id]:not([title="文件导航"]) [data-row-main]').first().click();
  await pin.waitFor({ state: "hidden" });
  await at("list");
}
// 翻出旧消息后切走再回来，内容与阅读位置都不变。
async function history(link) {
  const p = link.page;
  await open(p, "长对话");
  const chat = await box(p.getByText(/^历史回答/).last());
  // 先像真人一样用滚轮离开底部，否则刚打开时的贴底会把位置拉回去。
  await readUp(p, chat);
  const older = link.wait("get_session_history");
  const at = await chat.evaluate((e) => (e.scrollTop = 0));
  await older;
  await p.waitForFunction(({ chat, at }) => chat.scrollTop > at, { chat, at });
  await paint(p);
  await chat.evaluate((e) => (e.scrollTop = 300));
  await paint(p);
  const place = await anchor(chat);
  await open(p, "网络恢复");
  await open(p, "长对话");
  const text = p.getByText(place.text, { exact: true });
  await text.waitFor();
  await paint(p);
  const back = await anchor(await box(text));
  assert.equal(back.text, place.text);
  assert.ok(Math.abs(back.top - place.top) < 1);
}
// 重载等于进程被系统回收：只剩磁盘上的草稿。
async function restart(link) {
  const p = link.page;
  const fresh = p.getByRole("button", { name: "新建会话" }).first();
  const input = p.getByPlaceholder("发消息给 Mock");
  const image = p.locator('img[src^="data:image/"]');
  await fresh.click();
  await p.getByRole("button", { name: "project", exact: true }).first().waitFor();
  await input.fill("重启前写了一半");
  await p.locator('input[type="file"]').setInputFiles({
    name: "草稿图.png",
    mimeType: "image/png",
    buffer: Buffer.from(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
      "base64",
    ),
  });
  await image.waitFor();
  const before = await p.locator("main").innerText();
  await p.reload();
  await p.locator("[data-session-id]").first().waitFor();
  await fresh.click();
  await image.waitFor();
  assert.equal(await input.inputValue(), "重启前写了一半");
  assert.equal(await p.locator("main").innerText(), before);
  await input.fill("");
  await p.getByLabel("移除", { exact: true }).click();
  await image.waitFor({ state: "detached" });
}
await run(async (d, m, gate) => {
  console.log("1 · 流式断网与接续");
  await network(d, m, gate);
  console.log("2 · 子会话草稿");
  await child(d, gate);
  await open(d.page, "长对话");
  console.log("3 · 长对话滚动");
  await scrolling(d, m, send);
  console.log("4 · 双端同步");
  await sync(d, m);
  console.log("5 · 文件与返回");
  await navigate(m);
  await resume(d);
  console.log("6 · 大文件与整文件差异");
  await wholeFile(d, "长对话", false);
  await wholeFile(m, "文件导航", true);
  console.log("7 · 提问和审批");
  await decisions(d);
  console.log("8 · 手机触摸上滑");
  const reading = await touchScroll(m);
  console.log("9 · 上翻时发消息");
  await sendWhileReading(m, reading);
  console.log("10 · 手机横滑");
  await gestures(m);
  console.log("11 · 翻出的旧消息");
  await history(d);
  console.log("12 · 重启后草稿");
  for (const link of [d, m]) await restart(link);
});
