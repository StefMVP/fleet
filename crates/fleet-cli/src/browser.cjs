// Embedded in fleet so the profile always travels with the CLI.
const fs = require("node:fs");
const os = require("node:os");
const { execFileSync } = require("node:child_process");
const { join } = require("node:path");
const viewport = { width: 1440, height: 900 };
const minFps = 59.5;

const executablePath = process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH ||
  os.homedir() + "/.local/share/fleet/browser/chromium";

function sample(hevc) {
  return execFileSync("ffmpeg", [
    "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=12:duration=5",
    "-c:v", hevc ? "libx265" : "libx264", "-profile:v", "main", "-pix_fmt", "yuv420p",
    "-threads", "2", "-preset", "fast",
    ...(hevc ? ["-x265-params", "pools=none:frame-threads=2:log-level=error", "-tag:v", "hvc1"] : []),
    "-movflags", "frag_keyframe+empty_moov", "-f", "mp4", "pipe:1",
  ]).toString("base64");
}

async function play(data) {
  const canvas = document.createElement("canvas");
  canvas.width = innerWidth;
  canvas.height = innerHeight;
  document.body.style.margin = "0";
  document.body.append(canvas);
  const gl = canvas.getContext("webgl2");
  const renderer = gl.getParameter(gl.getExtension("WEBGL_debug_renderer_info").UNMASKED_RENDERER_WEBGL);
  const video = document.createElement("video");
  video.style.cssText = "position:absolute;inset:0;opacity:0.6";
  document.body.append(video);
  video.muted = true;
  let frames = 0;
  function count() {
    frames++;
    video.requestVideoFrameCallback(count);
  }
  video.requestVideoFrameCallback(count);
  let first, last, draws = 0;
  function draw(now) {
    gl.clearColor((now % 1000) / 1000, 0, 0, 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    if (video.currentTime >= 0.5 && !gl.isContextLost()) {
      first ??= now;
      last = now;
      draws++;
    }
    if (!video.ended) requestAnimationFrame(draw);
  }
  requestAnimationFrame(draw);
  const result = await new Promise(resolve => {
    setTimeout(() => resolve("timeout"), 12000);
    video.onerror = () => resolve(video.error.message);
    video.onended = () => resolve("ended");
    video.src = "data:video/mp4;base64," + data;
    video.play().catch(error => resolve(error.message));
  });
  const { totalVideoFrames, droppedVideoFrames } = video.getVideoPlaybackQuality();
  const fps = last - first >= 4000 ? 1000 * (draws - 1) / (last - first) : 0;
  return { result, frames, totalVideoFrames, droppedVideoFrames, seconds: video.currentTime, renderer, fps,
    width: video.videoWidth, error: video.error?.code ?? 0 };
}

// Serve the private fixture only to this page. No listening socket or archive credentials.
async function twin(browser, dir) {
  const page = await browser.newPage({ viewport, serviceWorkers: "block" });
  const session = await page.context().newCDPSession(page);
  const decoders = [];
  session.on("Media.playerPropertiesChanged", ({ properties }) => {
    for (const p of properties) if (p.name === "kVideoDecoderName") decoders.push(p.value);
  });
  await session.send("Media.enable");
  const { reportUrl, store, camera, start, clips } = JSON.parse(fs.readFileSync(join(dir, "manifest.json"), "utf8"));
  const url = new URL(reportUrl);
  const epoch = Date.parse(start) / 1000;
  if (url.origin !== "http://127.0.0.1:7795" || url.search || url.hash ||
      !Number.isInteger(epoch) || !start.endsWith("Z") || !/^\d+$/.test(store) || !/^ch\d+$/.test(camera))
    throw new Error("Invalid twin manifest. Expected a loopback report URL, store, camera and UTC start.");
  const day = start.slice(0, 10);
  const archive = `http://127.0.0.1:7796/${store}/${camera}/`;
  const html = fs.readFileSync(join(dir, "private.html"), "utf8")
    .replace("__ARCHIVE_TOKEN__", require("node:crypto").randomBytes(32).toString("hex"));
  for (const clip of clips) {
    if (!Number.isInteger(clip.start) || !Number.isFinite(clip.duration) || clip.duration <= 0)
      throw new Error("Invalid clip start or duration");
    clip.body = fs.readFileSync(join(dir, clip.start + ".mp4"));
  }
  await page.route("**/*", route => {
    const request = route.request();
    const target = request.url().split("?")[0];
    if (target === reportUrl) return route.fulfill({ body: html, contentType: "text/html; charset=utf-8",
      headers: { "Content-Security-Policy": "sandbox allow-scripts allow-downloads allow-popups" } });
    if (!target.startsWith(archive)) return route.abort();
    const key = target.slice(archive.length);
    const headers = { "Access-Control-Allow-Origin": "null", "Access-Control-Allow-Headers": "X-Twin",
      "Access-Control-Expose-Headers": "X-Start,X-Duration" };
    if (request.method() === "OPTIONS") return route.fulfill({ status: 204, headers });
    if (key === "days") return route.fulfill({ json: [day], headers });
    const clip = clips.find(c => c.start <= Number(key) && Number(key) < c.start + c.duration);
    if (!clip) return route.fulfill({ status: 204, headers });
    return route.fulfill({ body: clip.body, contentType: "video/mp4",
      headers: { ...headers, "X-Start": String(clip.start), "X-Duration": String(clip.duration) } });
  });
  url.search = new URLSearchParams({ store, day, t: start, camera, mix: "60" });
  await page.goto(url.href);
  await page.waitForSelector(`canvas[data-ready=true][aria-label="Store ${store}"]`);
  await page.waitForSelector("video.recording[data-utc]");
  await page.getByRole("button", { name: "Play", exact: true }).click();
  await page.waitForFunction(t => Number(document.querySelector("video.recording")?.dataset.utc) > t + 1, epoch);
  const stats = await page.evaluate(async () => {
    const canvas = document.querySelector("canvas");
    const gl = canvas.getContext("webgl2");
    const renderer = gl.getParameter(gl.getExtension("WEBGL_debug_renderer_info").UNMASKED_RENDERER_WEBGL);
    const start = performance.now(), first = Number(canvas.dataset.frames);
    let changes = 0, missing = 0, last, maxGap = 0, previous = start;
    do {
      await new Promise(requestAnimationFrame);
      const now = performance.now();
      maxGap = Math.max(maxGap, now - previous);
      previous = now;
      const video = document.querySelector("video.recording");
      const utc = Number(video?.dataset.utc);
      if (!utc || video.error || getComputedStyle(video).opacity !== "0.6" || !video.checkVisibility()) missing++;
      if (utc > last) changes++;
      last = utc;
    } while (previous - start < 60000);
    const ms = previous - start, frames = Number(canvas.dataset.frames) - first;
    return { renderer, ms, frames, fps: 1000 * frames / ms, changes, missing, maxGap, last };
  });
  console.log(JSON.stringify({ twin: stats, decoders }));
  if (!(stats.fps >= minFps && stats.last >= epoch + 60 && stats.changes >= 60)
      || stats.missing || /swiftshader|llvmpipe/i.test(stats.renderer)
      || !decoders.length || decoders.some(name => name !== "VaapiVideoDecoder")) process.exitCode = 1;
}

async function checkSubsurfaces(browser) {
  const dir = fs.mkdtempSync(join(os.tmpdir(), "fleet-browser-subsurface-"));
  const context = await browser.newContext({ acceptDownloads: true, viewport });
  try {
    const page = await context.newPage();
    await page.setContent(
      '<a id="link" href="http://127.0.0.1:9999/check">link</a>' +
      '<a id="dl" download="fleet-check.txt" href="data:text/plain,ok">dl</a>'
    );
    // Link hover creates StatusBubbleViews; download opens the download bubble.
    // Compositors without wl_subcompositor (such as gamescope) crash Chromium here.
    await page.locator("#link").hover();
    const [download] = await Promise.all([
      page.waitForEvent("download"),
      page.locator("#dl").click(),
    ]);
    const saved = join(dir, "fleet-check.txt");
    await download.saveAs(saved);
    const body = fs.readFileSync(saved, "utf8");
    if (body !== "ok") throw new Error("Unexpected download body: " + body);
    // Verify viewports larger than the 1920x1080 headless output resize cleanly
    // (kiosk-shell forces fullscreen bounds and disconnects Chromium on larger viewports).
    for (const vp of [{ width: 2048, height: 1110 }, { width: 1600, height: 1200 }, { width: 1024, height: 768 }]) {
      await page.setViewportSize(vp);
      const got = await page.evaluate(() => ({ width: window.innerWidth, height: window.innerHeight }));
      if (got.width !== vp.width || got.height !== vp.height)
        throw new Error(`Viewport resize mismatch: expected ${vp.width}x${vp.height}, got ${got.width}x${got.height}`);
    }
    console.log(JSON.stringify({ subsurfaces: "ok", hover: true, download: true, resize: true }));
  } finally {
    await context.close().catch(() => {});
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function check(plain) {
  if (os.hostname().split(".")[0] === "lab" && process.env.FLEET_ALLOW_REAL_DISPLAY !== "1")
    throw new Error("Run browser checks on a fleet worker. Lab is disabled.");
  const { chromium } = require(require.resolve("playwright-core", {
    paths: [__dirname, os.homedir() + "/.cache/fleet/browser"],
  }));
  const binary = plain ? "/usr/bin/chromium" : executablePath;
  const browser = await chromium.launch({ executablePath: binary });
  try {
    console.log(os.hostname(), browser.version(), plain ? "plain" : binary);
    await checkSubsurfaces(browser);
    for (const codec of ["HEVC", "H264"]) {
      const page = await browser.newPage({ viewport });
      const session = await page.context().newCDPSession(page);
      const properties = {};
      session.on("Media.playerPropertiesChanged", event => {
        for (const { name, value } of event.properties) properties[name] = value;
      });
      await session.send("Media.enable");
      const support = await page.evaluate(() => Object.fromEntries(
        ["hvc1.1.6.L93.B0", "hev1.1.6.L93.B0", "avc1.4D401F"].map(id =>
          [id.split(".")[0], MediaSource.isTypeSupported('video/mp4; codecs="' + id + '"')])));
      const playback = await page.evaluate(play, sample(codec === "HEVC"));
      const decoder = properties.kVideoDecoderName;
      const hardware = properties.kIsPlatformVideoDecoder === "true";
      console.log(JSON.stringify({ codec, support, ...playback, decoder, hardware }));
      if (!(codec === "HEVC" ? support.hvc1 && support.hev1 : support.avc1)
          || playback.result !== "ended" || playback.error || playback.frames !== 60 || playback.seconds < 4.9
          || playback.totalVideoFrames !== 60 || playback.droppedVideoFrames !== 0
          || !(playback.fps >= minFps) || /swiftshader|llvmpipe/i.test(playback.renderer)
          || !playback.width || !hardware || decoder !== "VaapiVideoDecoder") process.exitCode = 1;
      await page.close();
    }
    const index = process.argv.indexOf("--twin-dir");
    if (index !== -1) await twin(browser, process.argv[index + 1]);
  } finally {
    await browser.close();
  }
}

check(process.argv.includes("--plain")).catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
