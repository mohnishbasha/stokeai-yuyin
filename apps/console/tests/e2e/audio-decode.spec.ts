// Real browser engines decode audio made by yuyin-audio (S3-T04, S3-T05; TEST_PLAN AU-17, AU-27).
// The fixtures are a synthetic 440 Hz tone written by the Rust example
// crates/yuyin-audio/examples/browser_fixtures.rs (`bun run audio:fixtures` from apps/console
// runs it). Nothing here is a committed binary. The specs fail, they do not skip, when the
// fixtures are missing. They run on Playwright's Chromium, Firefox and WebKit builds, which is
// not Chrome, Firefox or Safari as shipped: Playwright WebKit is not Safari.
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import type { Page } from "@playwright/test";
import { ANONYMOUS_STATE, expect, test } from "./fixtures";

test.use({ storageState: ANONYMOUS_STATE });

const FIXTURE_DIR =
  process.env.YUYIN_AUDIO_FIXTURES ?? path.join(import.meta.dirname, ".audio-fixtures");
const ROUTE = "/__audio/";
/** Content-Type per format, as served by `POST /v1/speech` (AU-13). */
const CONTENT_TYPES: Record<string, string> = {
  "tone.ogg": "audio/ogg; codecs=opus",
  "tone.wav": "audio/wav",
  "tone.pcm": "audio/pcm;rate=24000",
};
/** Opus pre-skip trimming and 20 ms framing allow a little less than the 2% of AU-20 here. */
const DURATION_TOLERANCE = 0.02;
/** A sine of peak 0.5 has an RMS of 0.5 / sqrt(2). */
const EXPECTED_RMS_TOLERANCE = 0.03;
const SILENCE_FLOOR = 0.05;

interface Meta {
  sampleRate: number;
  channels: number;
  samples: number;
  toneHz: number;
  amplitude: number;
}

function meta(): Meta {
  const file = path.join(FIXTURE_DIR, "tone.json");
  if (!existsSync(file)) {
    throw new Error(
      `audio fixtures missing in ${FIXTURE_DIR}; run: cargo run -p yuyin-audio --example browser_fixtures -- ${FIXTURE_DIR}`,
    );
  }
  return JSON.parse(readFileSync(file, "utf8")) as Meta;
}

test.beforeEach(async ({ page }) => {
  meta();
  await page.route(`**${ROUTE}*`, async (route) => {
    const name = new URL(route.request().url()).pathname.slice(ROUTE.length);
    const type = CONTENT_TYPES[name];
    if (type === undefined) return route.fulfill({ status: 404 });
    return route.fulfill({
      status: 200,
      headers: { "content-type": type, "cache-control": "no-store" },
      body: readFileSync(path.join(FIXTURE_DIR, name)),
    });
  });
  await page.goto("/healthz");
});

interface Decoded {
  sampleRate: number;
  channels: number;
  length: number;
  duration: number;
  rms: number;
  /** Largest absolute difference from the expected sine, or null when not compared. */
  maxError: number | null;
}

interface Played {
  contextState: string;
  advanced: number;
  peak: number;
  ended: boolean;
}

/**
 * Runs in the page. Builds the AudioBuffer for `kind` ("decode": decodeAudioData on the fetched
 * bytes; "pcm": s16le wrapped by hand), checks it, then plays it through a running Web Audio
 * graph (source, analyser, zero gain, destination) and samples the analyser while it plays.
 */
async function webAudio(
  page: Page,
  kind: "decode" | "pcm",
  file: string,
  m: Meta,
  contextRate: number | undefined,
  compare: boolean,
): Promise<{ decoded: Decoded; played: Played }> {
  return page.evaluate(
    async ({ kind, file, m, contextRate, compare, route }) => {
      const bytes = await (await fetch(`${route}${file}`)).arrayBuffer();
      const ctx = new AudioContext(contextRate === undefined ? {} : { sampleRate: contextRate });
      let buffer: AudioBuffer;
      if (kind === "decode") {
        buffer = await ctx.decodeAudioData(bytes.slice(0));
      } else {
        const ints = new Int16Array(bytes);
        const floats = new Float32Array(ints.length);
        for (let i = 0; i < ints.length; i += 1) floats[i] = (ints[i] ?? 0) / 32768;
        buffer = ctx.createBuffer(1, floats.length, m.sampleRate);
        buffer.copyToChannel(floats, 0);
      }
      const data = buffer.getChannelData(0);
      let sum = 0;
      let maxError = 0;
      for (let i = 0; i < data.length; i += 1) {
        const v = data[i] ?? 0;
        sum += v * v;
        if (compare) {
          const want = m.amplitude * Math.sin((2 * Math.PI * m.toneHz * i) / m.sampleRate);
          maxError = Math.max(maxError, Math.abs(v - want));
        }
      }
      const decoded = {
        sampleRate: buffer.sampleRate,
        channels: buffer.numberOfChannels,
        length: buffer.length,
        duration: buffer.duration,
        rms: Math.sqrt(sum / data.length),
        maxError: compare ? maxError : null,
      };

      const analyser = ctx.createAnalyser();
      analyser.fftSize = 2048;
      const gain = ctx.createGain();
      gain.gain.value = 0;
      const source = ctx.createBufferSource();
      source.buffer = buffer;
      source.connect(analyser);
      analyser.connect(gain);
      gain.connect(ctx.destination);
      const state = { ended: false };
      source.onended = () => {
        state.ended = true;
      };
      await ctx.resume();
      const t0 = ctx.currentTime;
      source.start();
      let peak = 0;
      const frame = new Float32Array(analyser.fftSize);
      const deadline = performance.now() + buffer.duration * 1000 + 3000;
      while (!state.ended && performance.now() < deadline) {
        analyser.getFloatTimeDomainData(frame);
        for (const v of frame) peak = Math.max(peak, Math.abs(v));
        await new Promise((resolve) => setTimeout(resolve, 20));
      }
      const played = {
        contextState: ctx.state,
        advanced: ctx.currentTime - t0,
        peak,
        ended: state.ended,
      };
      await ctx.close();
      return { decoded, played };
    },
    { kind, file, m, contextRate, compare, route: ROUTE },
  );
}

/** Non-silent output rendered offline at 24 kHz: the graph runs to the end, no audio device needed. */
async function renderOffline(page: Page, file: string): Promise<number> {
  return page.evaluate(
    async ({ file, route }) => {
      const bytes = await (await fetch(`${route}${file}`)).arrayBuffer();
      const probe = new OfflineAudioContext(1, 1, 24000);
      const buffer = await probe.decodeAudioData(bytes);
      const offline = new OfflineAudioContext(1, buffer.length, 24000);
      const source = offline.createBufferSource();
      source.buffer = buffer;
      source.connect(offline.destination);
      source.start();
      const rendered = (await offline.startRendering()).getChannelData(0);
      let sum = 0;
      for (const v of rendered) sum += v * v;
      return Math.sqrt(sum / rendered.length);
    },
    { file, route: ROUTE },
  );
}

function expectedRms(m: Meta): number {
  return m.amplitude / Math.SQRT2;
}

function expectPlayed(played: Played, duration: number): void {
  expect(played.contextState).toBe("running");
  expect(played.ended).toBe(true);
  expect(played.advanced).toBeGreaterThan(duration * 0.9);
  expect(played.peak).toBeGreaterThan(SILENCE_FLOOR);
}

test.describe("e2e_audio_webaudio_decodesandplays", () => {
  test("e2e_audio_wav_webaudio_decodesandplays: streamed WAV with the maximum-length header", async ({
    page,
  }) => {
    const m = meta();
    const header = readFileSync(path.join(FIXTURE_DIR, "tone.wav")).subarray(0, 44);
    // The documented streaming header: RIFF size and data size are both 0xFFFFFFFF.
    expect(header.readUInt32LE(4)).toBe(0xffffffff);
    expect(header.readUInt32LE(40)).toBe(0xffffffff);

    const { decoded, played } = await webAudio(page, "decode", "tone.wav", m, m.sampleRate, true);
    expect(decoded.sampleRate).toBe(24000);
    expect(decoded.channels).toBe(1);
    expect(decoded.length).toBe(m.samples);
    expect(decoded.duration).toBeCloseTo(m.samples / m.sampleRate, 6);
    // Close to the int16 quantisation step: the samples are the 24 kHz tone, not a resampled one.
    expect(decoded.maxError).toBeLessThan(0.001);
    expect(Math.abs(decoded.rms - expectedRms(m))).toBeLessThan(EXPECTED_RMS_TOLERANCE);
    expectPlayed(played, decoded.duration);
    expect(Math.abs((await renderOffline(page, "tone.wav")) - expectedRms(m))).toBeLessThan(
      EXPECTED_RMS_TOLERANCE,
    );
  });

  test("e2e_audio_wav_webaudio_decodesandplays: default context rate keeps the duration", async ({
    page,
  }) => {
    const m = meta();
    const { decoded } = await webAudio(page, "decode", "tone.wav", m, undefined, false);
    expect(decoded.channels).toBe(1);
    expect(Math.abs(decoded.duration - m.samples / m.sampleRate)).toBeLessThan(
      (m.samples / m.sampleRate) * DURATION_TOLERANCE,
    );
  });

  test("e2e_audio_pcm_webaudio_decodesandplays: s16le wrapped in an AudioBuffer", async ({
    page,
  }) => {
    const m = meta();
    const { decoded, played } = await webAudio(page, "pcm", "tone.pcm", m, undefined, true);
    expect(decoded.sampleRate).toBe(24000);
    expect(decoded.channels).toBe(1);
    expect(decoded.length).toBe(m.samples);
    expect(decoded.maxError).toBeLessThan(0.001);
    expect(Math.abs(decoded.rms - expectedRms(m))).toBeLessThan(EXPECTED_RMS_TOLERANCE);
    expectPlayed(played, decoded.duration);
  });
});

test.describe("e2e_audio_opus_browserengines_decodeandplay", () => {
  test("decodeAudioData decodes Ogg Opus to 24 kHz mono with the expected duration", async ({
    page,
  }) => {
    const m = meta();
    const { decoded, played } = await webAudio(page, "decode", "tone.ogg", m, m.sampleRate, false);
    const expected = m.samples / m.sampleRate;
    expect(decoded.sampleRate).toBe(24000);
    expect(decoded.channels).toBe(1);
    expect(Math.abs(decoded.duration - expected)).toBeLessThan(expected * DURATION_TOLERANCE);
    expect(Math.abs(decoded.rms - expectedRms(m))).toBeLessThan(EXPECTED_RMS_TOLERANCE);
    expectPlayed(played, decoded.duration);
  });

  test("an <audio> element plays the Ogg Opus response", async ({ page, browserName }) => {
    const result = await page.evaluate(
      async ({ route }) => {
        const audio = document.createElement("audio");
        audio.muted = true;
        audio.src = `${route}tone.ogg`;
        document.body.append(audio);
        const ended = new Promise<boolean>((resolve) => {
          audio.addEventListener("ended", () => {
            resolve(true);
          });
          audio.addEventListener("error", () => {
            resolve(false);
          });
          setTimeout(() => {
            resolve(false);
          }, 10_000);
        });
        await audio.play();
        const finished = await ended;
        return {
          finished,
          error: audio.error?.code ?? null,
          duration: audio.duration,
          currentTime: audio.currentTime,
        };
      },
      { route: ROUTE },
    );
    const m = meta();
    const expected = m.samples / m.sampleRate;
    expect(result.error, `${browserName} media error`).toBeNull();
    expect(result.finished).toBe(true);
    expect(Math.abs(result.currentTime - expected)).toBeLessThan(expected * 0.1);
    if (Number.isFinite(result.duration)) {
      expect(Math.abs(result.duration - expected)).toBeLessThan(expected * DURATION_TOLERANCE);
    }
  });
});
