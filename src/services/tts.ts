import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { PlaybackEventPayload } from "./ttsPlaybackState";

export interface TtsVoice {
  id: string;
  name: string;
  language: string;
  gender: string;
}

export interface TtsResult {
  audio_path: string;
  cached: boolean;
  audio_data_url?: string | null;
  mime_type?: string | null;
}

export interface TtsCacheStats {
  hits: number;
  misses: number;
  entries: number;
  total_bytes: number;
  hit_rate: number;
  legacy_mp3_purged: number;
}

export type TtsEngine = "system" | "edge";

export interface TtsSettings {
  engine: TtsEngine;
  voice: string;
  rate: number;
  pitch: number;
  volume: number;
}

export const DEFAULT_TTS_SETTINGS: TtsSettings = {
  engine: "edge",
  voice: "zh-CN-XiaoxiaoNeural",
  rate: 0,
  pitch: 0,
  volume: 100,
};

const FALLBACK_EDGE_VOICES: TtsVoice[] = [
  { id: "zh-CN-XiaoxiaoNeural", name: "晓晓 - 中文普通话", language: "zh-CN", gender: "Female" },
  { id: "zh-CN-XiaoyiNeural", name: "晓伊 - 中文普通话", language: "zh-CN", gender: "Female" },
  { id: "zh-CN-YunjianNeural", name: "云健 - 中文普通话", language: "zh-CN", gender: "Male" },
  { id: "zh-CN-YunxiNeural", name: "云希 - 中文普通话", language: "zh-CN", gender: "Male" },
  { id: "zh-CN-YunxiaNeural", name: "云夏 - 中文普通话", language: "zh-CN", gender: "Male" },
  { id: "zh-CN-YunyangNeural", name: "云扬 - 中文普通话", language: "zh-CN", gender: "Male" },
  { id: "zh-CN-liaoning-XiaobeiNeural", name: "晓北 - 东北方言", language: "zh-CN-liaoning", gender: "Female" },
  { id: "zh-CN-shaanxi-XiaoniNeural", name: "晓妮 - 陕西方言", language: "zh-CN-shaanxi", gender: "Female" },
  { id: "zh-HK-HiuGaaiNeural", name: "曉佳 - 粤语香港", language: "zh-HK", gender: "Female" },
  { id: "zh-HK-HiuMaanNeural", name: "曉曼 - 粤语香港", language: "zh-HK", gender: "Female" },
  { id: "zh-HK-WanLungNeural", name: "雲龍 - 粤语香港", language: "zh-HK", gender: "Male" },
  { id: "zh-TW-HsiaoChenNeural", name: "曉臻 - 中文台湾", language: "zh-TW", gender: "Female" },
  { id: "zh-TW-HsiaoYuNeural", name: "曉雨 - 中文台湾", language: "zh-TW", gender: "Female" },
  { id: "zh-TW-YunJheNeural", name: "雲哲 - 中文台湾", language: "zh-TW", gender: "Male" },
  { id: "en-US-JennyNeural", name: "Jenny - English US", language: "en-US", gender: "Female" },
  { id: "en-US-AriaNeural", name: "Aria - English US", language: "en-US", gender: "Female" },
  { id: "en-US-GuyNeural", name: "Guy - English US", language: "en-US", gender: "Male" },
  { id: "ja-JP-NanamiNeural", name: "Nanami - 日本語", language: "ja-JP", gender: "Female" },
  { id: "ja-JP-KeitaNeural", name: "Keita - 日本語", language: "ja-JP", gender: "Male" },
  { id: "ko-KR-SunHiNeural", name: "SunHi - 한국어", language: "ko-KR", gender: "Female" },
];
const MAX_EDGE_CHUNK_BYTES = 3_600;
let voicesCache: TtsVoice[] | null = null;
let voicesRequest: Promise<TtsVoice[]> | null = null;

export function splitTextForEdgeTts(text: string): string[] {
  const chunks: string[] = [];
  const encoder = new TextEncoder();
  let current = "";
  let bytes = 0;
  for (const char of text) {
    const length = encoder.encode(char).length;
    if (bytes + length > MAX_EDGE_CHUNK_BYTES) {
      if (current.trim()) chunks.push(current.trim());
      current = "";
      bytes = 0;
    }
    current += char;
    bytes += length;
  }
  if (current.trim()) chunks.push(current.trim());
  return chunks;
}

export function listEdgeVoices(): Promise<TtsVoice[]> {
  if (voicesCache) return Promise.resolve(voicesCache);
  if (voicesRequest) return voicesRequest;
  const request = invoke<TtsVoice[]>("tts_list_voices").then((response) => {
    const voices = Array.isArray(response) ? response.filter((voice) =>
      voice && typeof voice.id === "string" && !!voice.id &&
      typeof voice.name === "string" && typeof voice.language === "string" &&
      typeof voice.gender === "string"
    ) : [];
    // 离线、空列表或异常数据只使用临时兜底，下次打开设置仍可重新获取。
    if (!voices.length) return FALLBACK_EDGE_VOICES;
    if (voicesRequest === request) voicesCache = voices;
    return voices;
  }).catch(() => FALLBACK_EDGE_VOICES).finally(() => {
    if (voicesRequest === request) voicesRequest = null;
  });
  voicesRequest = request;
  return request;
}

/** 拉取后端累计的 TTS 缓存命中率指标，便于诊断 / 显示给用户。 */
export async function getTtsCacheStats(): Promise<TtsCacheStats> {
  return invoke<TtsCacheStats>("tts_cache_stats");
}

export function clearVoicesCache() {
  voicesCache = null;
  voicesRequest = null;
}

export class TtsPlayer {
  private systemUtterance: SpeechSynthesisUtterance | null = null;
  private playing = false;
  private activeReject: ((reason?: any) => void) | null = null;
  private playbackToken = 0;
  private activePlaybackId = 0;
  private chunkResolve: (() => void) | null = null;
  private pendingPlay = false;
  private earlyEnded = new Set<number>();
  private latestStartedId = 0;
  private disposed = false;
  private listenerPromise: Promise<void> | null = null;
  private unlisteners: (() => void)[] = [];

  get isPlaying() {
    return this.playing;
  }

  preparePlayback() {
    // Native Edge playback no longer needs a browser media unlock.
  }

  private ensurePlaybackListeners() {
    if (this.listenerPromise) return this.listenerPromise;
    const partial: (() => void)[] = [];
    const request = (async () => {
      try {
        partial.push(await listen<PlaybackEventPayload>("tts-playback-ended", event => {
          if (!this.disposed) this.handlePlaybackEnded(event.payload?.playback_id ?? 0);
        }));
        if (this.disposed) throw new Error("Aborted");
        partial.push(await listen<PlaybackEventPayload>("tts-playback-started", event => {
          if (!this.disposed) this.handlePlaybackStarted(event.payload?.playback_id ?? 0);
        }));
        if (this.disposed) throw new Error("Aborted");
        this.unlisteners = partial.splice(0);
      } finally {
        partial.forEach(unlisten => unlisten());
      }
    })();
    this.listenerPromise = request;
    void request.catch(() => {
      if (this.listenerPromise === request) this.listenerPromise = null;
    });
    return request;
  }

  async speak(text: string, settings: TtsSettings): Promise<void> {
    if (!text.trim()) return;
    if (this.disposed) throw new Error("Aborted");
    if (settings.engine === "system") {
      this.stop();
      return this.speakWithSystem(text, settings);
    }

    this.stopLocal();
    const token = ++this.playbackToken;
    this.playing = true;
    // The outer promise is cancellable even while listener setup / synthesis IPC is pending.
    return new Promise<void>((resolve, reject) => {
      this.activeReject = reject;
      void this.playEdgeChunks(text, settings, token).then(() => {
        if (this.playbackToken !== token) return;
        this.clearEdgeState();
        resolve();
      }).catch(error => {
        if (this.playbackToken !== token) return;
        this.clearEdgeState();
        reject(this.toPlaybackError(error, "TTS playback failed"));
      });
    });
  }

  private async playEdgeChunks(text: string, settings: TtsSettings, token: number) {
    await this.ensurePlaybackListeners();
    for (const chunk of splitTextForEdgeTts(text)) {
      if (this.playbackToken !== token) return;
      this.pendingPlay = true;
      this.earlyEnded.clear();
      const id = await invoke<number>("tts_play", {
        text: chunk,
        voice: settings.voice,
        rate: settings.rate,
        pitch: settings.pitch,
        volume: settings.volume,
      });
      if (this.playbackToken !== token) return;
      this.pendingPlay = false;
      // Older preview/mock backends may not return a playback id.
      if (typeof id !== "number" || !Number.isFinite(id) || id <= 0) continue;
      if (this.latestStartedId > id) throw new Error("Aborted");
      if (this.earlyEnded.delete(id)) continue;
      this.activePlaybackId = id;
      // tts_play returns as soon as audio starts. Starting the next chunk
      // before this event would stop and replace the still-playing audio.
      await new Promise<void>(resolve => { this.chunkResolve = resolve; });
    }
  }

  private handlePlaybackStarted(playbackId: number) {
    if (!Number.isFinite(playbackId) || playbackId <= 0) return;
    this.latestStartedId = Math.max(this.latestStartedId, playbackId);
    // Another window can replace the native player without an ended event for
    // the old id. Cancel our old sequence rather than wait forever.
    if (this.activePlaybackId && playbackId > this.activePlaybackId) this.stopLocal();
  }

  handlePlaybackEnded(playbackId: number) {
    if (playbackId === 0) {
      if (this.activePlaybackId) this.stopLocal();
      return;
    }
    if (this.activePlaybackId === playbackId) {
      this.activePlaybackId = 0;
      const resolve = this.chunkResolve;
      this.chunkResolve = null;
      resolve?.();
    } else if (this.pendingPlay) {
      // A very short clip can finish before its IPC response reaches JS.
      this.earlyEnded.add(playbackId);
      if (this.earlyEnded.size > 64) this.earlyEnded.delete(this.earlyEnded.values().next().value!);
    }
  }

  private clearEdgeState() {
    this.playing = false;
    this.activePlaybackId = 0;
    this.activeReject = null;
    this.chunkResolve = null;
    this.pendingPlay = false;
    this.earlyEnded.clear();
  }

  private speakWithSystem(text: string, settings: TtsSettings): Promise<void> {
    if (!this.canUseSystemSpeech()) {
      return Promise.reject(new Error("System TTS is not available"));
    }

    const synth = window.speechSynthesis;
    synth.cancel();

    const utterance = new SpeechSynthesisUtterance(text);
    const voice = this.selectSystemVoice(settings.voice);
    if (voice) utterance.voice = voice;
    utterance.lang = voice?.lang || this.inferLanguage(settings.voice);
    utterance.rate = this.clamp(1 + settings.rate / 100, 0.1, 2);
    utterance.pitch = this.clamp(1 + settings.pitch / 50, 0, 2);
    utterance.volume = this.clamp(settings.volume / 100, 0, 1);

    this.systemUtterance = utterance;
    this.playing = true;

    return new Promise<void>((resolve, reject) => {
      let settled = false;
      this.activeReject = reject;

      const finish = (callback: () => void) => {
        if (settled) return;
        settled = true;
        if (this.systemUtterance === utterance) {
          this.systemUtterance = null;
          this.playing = false;
          this.activeReject = null;
        }
        utterance.onend = null;
        utterance.onerror = null;
        callback();
      };

      utterance.onend = () => finish(resolve);
      utterance.onerror = (event) => {
        finish(() => reject(new Error(event.error || "System TTS playback failed")));
      };

      try {
        synth.speak(utterance);
      } catch (err) {
        finish(() => reject(this.toPlaybackError(err, "System TTS playback failed")));
      }
    });
  }

  private canUseSystemSpeech() {
    return typeof window !== "undefined"
      && typeof window.speechSynthesis !== "undefined"
      && typeof SpeechSynthesisUtterance !== "undefined";
  }

  private selectSystemVoice(voiceId: string) {
    if (!this.canUseSystemSpeech()) return null;
    const voices = window.speechSynthesis.getVoices();
    const normalized = voiceId.toLowerCase();
    const lang = this.inferLanguage(voiceId).toLowerCase();
    const baseLang = lang.split("-")[0];

    return voices.find((voice) => voice.name.toLowerCase() === normalized || voice.voiceURI.toLowerCase() === normalized)
      || voices.find((voice) => voice.lang.toLowerCase() === lang)
      || voices.find((voice) => voice.lang.toLowerCase().startsWith(baseLang))
      || null;
  }

  private inferLanguage(voiceId: string) {
    return voiceId.match(/^[a-z]{2}-[A-Z]{2}/)?.[0] || "zh-CN";
  }

  private toPlaybackError(err: unknown, fallback: string) {
    if (err instanceof DOMException && err.name === "NotAllowedError") {
      return new Error("Playback was blocked. Click preview once and try again.");
    }
    if (err instanceof Error) return err;
    return new Error(String(err || fallback));
  }

  private clamp(value: number, min: number, max: number) {
    return Math.min(max, Math.max(min, value));
  }

  private stopLocal() {
    this.playbackToken += 1;
    if (this.systemUtterance) {
      this.systemUtterance.onend = null;
      this.systemUtterance.onerror = null;
      this.systemUtterance = null;
    }
    if (this.canUseSystemSpeech()) {
      window.speechSynthesis.cancel();
    }
    // 被打断的 speak 必须 reject 掉，否则调用方会永远 await 一个不会有结果的 Promise。
    const reject = this.activeReject;
    const resolveChunk = this.chunkResolve;
    this.clearEdgeState();
    resolveChunk?.();
    reject?.(new Error("Aborted"));
  }

  stop() {
    this.stopLocal();
    invoke("tts_stop").catch(() => {});
  }

  dispose() {
    if (this.disposed) return;
    this.disposed = true;
    if (this.playing) this.stop();
    else this.stopLocal();
    this.unlisteners.splice(0).forEach(unlisten => unlisten());
  }
}
