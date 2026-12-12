// Embedded in fleet so the profile always travels with the CLI.
const fs = require("node:fs");
const os = require("node:os");
const { execFileSync } = require("node:child_process");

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
  const video = document.createElement("video");
  document.body.append(video);
  video.muted = true;
  let frames = 0;
  function count() {
    frames++;
    video.requestVideoFrameCallback(count);
  }
  video.requestVideoFrameCallback(count);
  const result = await new Promise(resolve => {
    setTimeout(() => resolve("timeout"), 12000);
    video.onerror = () => resolve(video.error.message);
    video.onended = () => resolve("ended");
    video.src = "data:video/mp4;base64," + data;
    video.play().catch(error => resolve(error.message));
  });
  const { totalVideoFrames, droppedVideoFrames } = video.getVideoPlaybackQuality();
  return { result, frames, totalVideoFrames, droppedVideoFrames, seconds: video.currentTime,
    width: video.videoWidth, error: video.error?.code ?? 0 };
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
    for (const codec of ["HEVC", "H264"]) {
      const page = await browser.newPage();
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
          || playback.result !== "ended" || playback.error || playback.frames < 2 || playback.seconds < 4.9
          || !playback.width || !hardware) process.exitCode = 1;
      await page.close();
    }
  } finally {
    await browser.close();
  }
}

check(process.argv.includes("--plain")).catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
