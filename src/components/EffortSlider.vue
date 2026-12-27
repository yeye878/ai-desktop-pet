<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, shallowRef, watch } from "vue";
import { effortLabel, type AgentEffortOption } from "../services/agentModels";

const props = withDefaults(defineProps<{
  options: AgentEffortOption[];
  modelValue: string;
  disabled?: boolean;
}>(), { disabled: false });
const emit = defineEmits<{ change: [effortId: string] }>();

const stops = computed(() => [
  { id: "", label: "自动", description: "跟随本机默认强度" },
  ...props.options.map((option) => ({
    id: option.id,
    label: effortLabel(option.id, option.name),
    description: option.description || "",
  })),
]);
const selectedIndex = computed(() => Math.max(0,
  stops.value.findIndex((stop) => stop.id === (props.modelValue || "")),
));
// 自动、关闭，以及只支持低中档的模型，不触发高强度特效。
const energy = computed(() => {
  const id = shownStop.value.id.trim().toLowerCase();
  return ["high", "xhigh", "max", "ultra"].includes(id) ? id : undefined;
});
const isPeak = computed(() => !!energy.value && shownIndex.value === stops.value.length - 1);
const unavailable = computed(() => props.disabled || stops.value.length < 2);
const activePointerId = ref<number | null>(null);
const isDragging = computed(() => activePointerId.value !== null);
// 同一个元素从键盘切换到指针时可能仍匹配 :focus-visible。
const keyboardFocus = ref(false);
const dragRatio = ref<number | null>(null);
const shownIndex = computed(() => dragRatio.value === null ? selectedIndex.value : indexFromRatio(dragRatio.value));
const shownStop = computed(() => stops.value[shownIndex.value] ?? stops.value[0]);
const targetRatio = computed(() => dragRatio.value ?? ratioAtIndex(selectedIndex.value));
// 滑钮静止时端点内留 4px，刻度、抓取和点击共用这条轴。
const trackInset = 32;
const endClearance = 4;
const trackRef = ref<HTMLDivElement | null>(null);
const thumbRef = ref<HTMLDivElement | null>(null);
const trackWidth = ref(1);
const reducedMotion = ref(false);
const position = ref(targetRatio.value);
const trailPosition = ref(targetRatio.value);
type FluidParticle = {
  id: number;
  origin: number;
  x: number;
  y: number;
  vx: number;
  vy: number;
  age: number;
  life: number;
  size: number;
  phase: number;
};
const particles = shallowRef<FluidParticle[]>([]);
let particleId = 0;
let particleDistance = 0;
let positionVelocity = 0;
let trailVelocity = 0;
let lastPointerTime = 0;
let pointerOffset = 0;
let lastFrameTime = 0;
let frameId: number | null = null;
let mounted = false;
let motionQuery: MediaQueryList | null = null;

const lag = computed(() => reducedMotion.value ? 0 : clamp((position.value - trailPosition.value) * trackWidth.value, -34, 34));
const strain = computed(() => lag.value / 34);
const thumbStyle = computed(() => ({
  left: trackPosition(position.value),
  width: (trackInset - endClearance) * 2 + "px",
  "--island-pivot": position.value * 100 + "%",
  // 抵消滑钮两端的留白，让透镜下的原点始终和轨道左端重合。
  "--lens-offset": (position.value * 2 - 1) * endClearance + "px",
  "--shine": 24 + position.value * 45 - strain.value * 11 + "%",
  transform: `translate(-50%, -50%) scale(${1 + Math.abs(strain.value) * 0.1}, ${1 - Math.abs(strain.value) * 0.06}) skewX(${-strain.value * 1.5}deg)`,
}));
const trailStyle = computed(() => ({
  left: trackPosition(position.value, -lag.value * 0.7),
  width: `${30 + Math.abs(lag.value) * 1.8}px`,
  opacity: Math.min(0.85, Math.abs(lag.value) / 22),
  transform: `translate(-50%, -50%) scale(${lag.value < 0 ? -1 : 1}, ${1 - Math.abs(strain.value) * 0.15})`,
}));
const tint = computed(() => {
  const palette = [
    { at: 0, rgb: [88, 172, 255] },
    { at: 0.63, rgb: [40, 130, 252] },
    { at: 1, rgb: [66, 114, 251] },
  ];
  const right = palette.findIndex((color) => color.at >= position.value);
  const end = palette[Math.max(1, right)];
  const start = palette[Math.max(1, right) - 1];
  const mix = clamp((position.value - start.at) / (end.at - start.at));
  return start.rgb.map((channel, index) => Math.round(channel + (end.rgb[index] - channel) * mix)).join(" ");
});

function clamp(value: number, min = 0, max = 1): number {
  return Math.min(max, Math.max(min, value));
}
function ratioAtIndex(index: number): number {
  return stops.value.length > 1 ? index / (stops.value.length - 1) : 0;
}
function indexFromRatio(ratio: number): number {
  return Math.round(clamp(ratio) * (stops.value.length - 1));
}
function trackPosition(ratio: number, offset = 0): string {
  return `calc(${ratio * 100}% + ${trackInset * (1 - 2 * ratio) + offset}px)`;
}
function ratioFromClientX(clientX: number): number {
  const rect = trackRef.value?.getBoundingClientRect();
  if (!rect || rect.width <= trackInset * 2) return targetRatio.value;
  trackWidth.value = rect.width - trackInset * 2;
  return stops.value.length > 1 ? clamp((clientX - rect.left - trackInset) / trackWidth.value) : 0;
}
function emitParticles(from: number, to: number, velocity: number) {
  if (reducedMotion.value) return;
  const distance = (to - from) * trackWidth.value;
  particleDistance += Math.abs(distance);
  const count = Math.min(8, Math.floor(particleDistance / 5));
  particleDistance %= 5;
  if (!count) return;
  const direction = Math.sign(distance);
  const speed = clamp(Math.abs(velocity) * trackWidth.value / 700);
  const emitted = Array.from({ length: count }, (_, index): FluidParticle => {
    const id = ++particleId;
    const phase = id * 2.39996;
    return {
      id,
      origin: from + (to - from) * (index + 1) / count,
      x: -direction * (19 + speed * 4),
      y: Math.sin(phase) * 10,
      vx: direction * (24 + speed * 90),
      vy: Math.cos(phase) * 14,
      age: 0,
      life: 0.36 + (id % 5) * 0.055,
      size: 1.8 + (id % 4) * 0.55 + speed * 0.9,
      phase,
    };
  });
  particles.value = [...particles.value, ...emitted].slice(-32);
}
function advanceParticles(dt: number) {
  particles.value = particles.value.filter((particle) => particle.age + dt < particle.life).map((particle) => ({
    ...particle,
    age: particle.age + dt,
    x: particle.x + particle.vx * dt,
    y: clamp(particle.y + (particle.vy + Math.sin(particle.age * 12 + particle.phase) * 18) * dt, -14, 14),
    vx: particle.vx * Math.exp(-3.5 * dt),
  }));
}
function particleStyle(particle: FluidParticle) {
  const remaining = 1 - particle.age / particle.life;
  return {
    left: trackPosition(particle.origin, particle.x),
    top: `calc(50% + ${particle.y}px)`,
    width: `${particle.size}px`,
    height: `${particle.size}px`,
    opacity: Math.min(1, particle.age / 0.04) * remaining * 0.85,
    transform: `translate(-50%, -50%) scale(${(1 + Math.abs(particle.vx) / 100) * remaining}, ${0.6 + remaining * 0.4})`,
  };
}
function stopMotion() {
  if (frameId !== null) window.cancelAnimationFrame(frameId);
  frameId = null;
  lastFrameTime = 0;
}
function resetMotion() {
  stopMotion();
  particles.value = [];
  particleDistance = 0;
  positionVelocity = 0;
  trailVelocity = 0;
  position.value = targetRatio.value;
  trailPosition.value = targetRatio.value;
}
function startMotion() {
  if (!mounted) return;
  if (reducedMotion.value || props.disabled || stops.value.length < 2) {
    resetMotion();
    return;
  }
  if (frameId === null) {
    trackWidth.value = Math.max(1, (trackRef.value?.getBoundingClientRect().width || 0) - trackInset * 2);
    lastFrameTime = performance.now();
    frameId = window.requestAnimationFrame(animate);
  }
}
function animate(time: number) {
  frameId = null;
  const elapsed = clamp((time - lastFrameTime) / 1000, 0, 0.032);
  lastFrameTime = time;
  const steps = Math.max(1, Math.ceil(elapsed / (1 / 120)));
  const dt = elapsed / steps;
  let nextPosition = position.value;
  let nextTrail = trailPosition.value;
  // 主体松手吸附，尾迹独立追随；短步积分避免低帧率下弹簧发散。
  for (let step = 0; step < steps; step += 1) {
    if (isDragging.value) {
      nextPosition = targetRatio.value;
      positionVelocity *= Math.exp(-16 * dt);
    } else {
      positionVelocity += ((targetRatio.value - nextPosition) * 360 - positionVelocity * 25) * dt;
      const proposed = nextPosition + positionVelocity * dt;
      nextPosition = clamp(proposed);
      if (proposed !== nextPosition) positionVelocity = 0;
    }
    trailVelocity += ((nextPosition - nextTrail) * 180 - trailVelocity * 20) * dt;
    nextTrail += trailVelocity * dt;
  }
  position.value = nextPosition;
  trailPosition.value = nextTrail;
  if (particles.value.length) advanceParticles(elapsed);
  const settled = Math.abs(nextPosition - targetRatio.value) < 0.0002
    && Math.abs(nextTrail - targetRatio.value) < 0.0002
    && Math.abs(positionVelocity) < 0.002 && Math.abs(trailVelocity) < 0.002;
  if (settled && particles.value.length === 0) resetMotion();
  else frameId = window.requestAnimationFrame(animate);
}

function updatePointer(clientX: number) {
  const ratio = ratioFromClientX(clientX - pointerOffset);
  const time = performance.now();
  const elapsed = Math.max(0.008, (time - lastPointerTime) / 1000);
  const delta = ratio - (dragRatio.value ?? ratio);
  if (delta !== 0 && !reducedMotion.value) {
    positionVelocity = clamp(positionVelocity * 0.35 + delta / elapsed * 0.65, -3, 3);
    emitParticles(dragRatio.value ?? ratio, ratio, positionVelocity);
  }
  lastPointerTime = time;
  dragRatio.value = ratio;
}
function releasePointer() {
  const pointerId = activePointerId.value;
  activePointerId.value = null;
  pointerOffset = 0;
  const track = trackRef.value;
  if (pointerId !== null && track?.hasPointerCapture(pointerId)) {
    try { track.releasePointerCapture(pointerId); } catch { /* 捕获目标可能已被移除。 */ }
  }
}
function cancelDrag(immediate = false) {
  releasePointer();
  dragRatio.value = null;
  if (immediate) resetMotion();
}
function onPointerDown(event: PointerEvent) {
  if (unavailable.value || activePointerId.value !== null || event.button !== 0 || !event.isPrimary) return;
  const track = trackRef.value;
  if (!track) return;
  event.preventDefault();
  const rect = track.getBoundingClientRect();
  // 键盘聚焦时胶囊已经展开，两侧超出静止滑钮的部分也可直接抓取。
  const onThumb = thumbRef.value?.contains(event.target as Node | null);
  pointerOffset = onThumb
    ? event.clientX - rect.left - trackInset - position.value * (rect.width - trackInset * 2)
    : 0;
  keyboardFocus.value = false;
  activePointerId.value = event.pointerId;
  dragRatio.value = ratioFromClientX(event.clientX - pointerOffset);
  lastPointerTime = performance.now();
  resetMotion();
  track.focus({ preventScroll: true });
  try { track.setPointerCapture(event.pointerId); } catch { cancelDrag(true); }
}
function onPointerMove(event: PointerEvent) {
  if (event.pointerId !== activePointerId.value) return;
  updatePointer(event.clientX);
}
function onPointerUp(event: PointerEvent) {
  if (event.pointerId !== activePointerId.value) return;
  updatePointer(event.clientX);
  const index = indexFromRatio(dragRatio.value ?? 0);
  releasePointer();
  commit(index);
  dragRatio.value = null;
  startMotion();
}
function onPointerCancel(event: PointerEvent) {
  if (event.pointerId === activePointerId.value) cancelDrag();
}
function commit(index: number) {
  if (unavailable.value) return;
  const stop = stops.value[index];
  if (stop && stop.id !== (props.modelValue || "")) emit("change", stop.id);
}
function selectStop(index: number) {
  if (unavailable.value) return;
  cancelDrag();
  commit(index);
}
function onKeydown(event: KeyboardEvent) {
  if (unavailable.value) return;
  let next: number | null = null;
  if (event.key === "ArrowLeft" || event.key === "ArrowDown") next = Math.max(0, shownIndex.value - 1);
  else if (event.key === "ArrowRight" || event.key === "ArrowUp") next = Math.min(stops.value.length - 1, shownIndex.value + 1);
  else if (event.key === "Home") next = 0;
  else if (event.key === "End") next = stops.value.length - 1;
  if (next !== null) {
    keyboardFocus.value = true;
    event.preventDefault();
    event.stopPropagation();
    selectStop(next);
  }
}
function onMotionPreferenceChange() {
  reducedMotion.value = motionQuery?.matches ?? false;
  if (reducedMotion.value) resetMotion();
}

watch(targetRatio, () => {
  if (dragRatio.value !== null) position.value = targetRatio.value;
  startMotion();
}, { flush: "sync" });
watch(() => props.disabled, (disabled) => { if (disabled) cancelDrag(true); }, { flush: "sync" });
watch(() => props.options, () => cancelDrag(true), { deep: true, flush: "sync" });
watch(() => props.modelValue, () => { if (isDragging.value) cancelDrag(); }, { flush: "sync" });

onMounted(() => {
  mounted = true;
  motionQuery = window.matchMedia("(prefers-reduced-motion: reduce)");
  onMotionPreferenceChange();
  motionQuery.addEventListener("change", onMotionPreferenceChange);
});
onBeforeUnmount(() => {
  mounted = false;
  releasePointer();
  stopMotion();
  motionQuery?.removeEventListener("change", onMotionPreferenceChange);
});
</script>

<template>
  <div
    class="effort-slider"
    :class="{
      disabled: unavailable,
      dragging: isDragging,
      'keyboard-focus': keyboardFocus,
      luminous: !!energy,
      peak: isPeak,
    }"
    :data-energy="energy"
    :style="{ '--effort-tint': tint, '--position': trackPosition(position) }"
  >
    <div class="effort-slider-head">
      <span class="effort-slider-caption">思考强度</span>
      <span class="effort-meter" aria-hidden="true">
        <i
          v-for="(option, index) in options"
          :key="option.id"
          :class="{ lit: index < shownIndex && shownStop.id !== 'off' }"
          :style="{ '--level': (index + 1) / options.length }"
        />
      </span>
    </div>
    <div class="effort-slider-scale">
      <div
        ref="trackRef"
        class="effort-slider-track"
        role="slider"
        :tabindex="unavailable ? -1 : 0"
        aria-label="思考强度"
        aria-orientation="horizontal"
        :aria-disabled="unavailable"
        :aria-valuemin="0"
        :aria-valuemax="stops.length - 1"
        :aria-valuenow="shownIndex"
        :aria-valuetext="shownStop.label"
        :aria-description="shownStop.description || undefined"
        @pointerdown="onPointerDown"
        @pointermove="onPointerMove"
        @pointerup="onPointerUp"
        @pointercancel="onPointerCancel"
        @lostpointercapture="onPointerCancel"
        @focus="keyboardFocus = !isDragging"
        @blur="keyboardFocus = false"
        @keydown="onKeydown"
      >
        <div class="effort-slider-rail" aria-hidden="true">
          <div class="effort-slider-fill" />
          <div class="effort-slider-trail" :style="trailStyle" />
          <span v-for="particle in particles" :key="particle.id" class="effort-slider-particle" :style="particleStyle(particle)" />
        </div>
        <span
          v-for="(stop, index) in stops"
          :key="stop.id"
          class="effort-slider-dot"
          :class="{ passed: index <= shownIndex }"
          :style="{ left: trackPosition(ratioAtIndex(index)) }"
          aria-hidden="true"
        />
        <span v-if="isPeak" class="effort-sparks" aria-hidden="true">
          <i /><i /><i />
        </span>
        <div
          ref="thumbRef"
          class="effort-slider-thumb"
          :style="thumbStyle"
          :title="isDragging ? undefined : shownStop.description || undefined"
          aria-hidden="true"
        >
          <div class="effort-island">
            <div class="effort-lens">
              <div class="effort-lens-image">
                <div class="effort-slider-fill" />
              </div>
            </div>
            <span class="effort-glint" />
            <span class="effort-island-value">{{ shownStop.label }}</span>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.effort-slider {
  --effort-spectrum: linear-gradient(90deg, #58acff, #2882fc 63%, #4272fb);
  --effort-accent: #3788fb;
  display: flex;
  flex-direction: column;
  min-width: 0;
  gap: 4px;
  padding: 7px 0 2px;
  border-radius: 12px;
  background: radial-gradient(ellipse 64% 60% at var(--position) 67%, rgb(var(--effort-tint) / 9%), transparent), #f8fafd99;
}
.effort-slider.disabled { opacity: .6; }
.effort-slider-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding-inline: 9px;
  line-height: 18px;
}
.effort-slider-caption {
  font-size: 12px;
  font-weight: 500;
  letter-spacing: .025em;
  -webkit-text-stroke: .18px;
  color: #303b4f;
}
.effort-meter {
  display: flex;
  align-items: end;
  gap: 2.5px;
  max-width: 45%;
}
.effort-meter i {
  width: 3px;
  height: calc(3px + var(--level) * 10px);
  border-radius: 2px;
  background: #dce3ee;
  transition: background-color 180ms ease;
}
.effort-meter i.lit {
  background: color-mix(in srgb, #38b9ff, var(--effort-accent) calc(var(--level) * 100%));
}
.effort-slider-scale { min-width: 0; container-type: inline-size; }
.effort-slider-track {
  position: relative;
  height: 46px;
  outline: none;
  touch-action: none;
  user-select: none;
  cursor: grab;
}
.keyboard-focus .effort-island { outline: 2px solid #306fce; outline-offset: 2px; }
.effort-slider-track[aria-disabled="true"] { cursor: default; }
.dragging .effort-slider-track { cursor: grabbing; }
.effort-slider-rail {
  position: absolute;
  inset: 50% 0 auto;
  height: 6px;
  transform: translateY(-50%);
  /* 保持填充与滑块共用全长坐标，收进两端，避免滑块停靠时露出短尾。 */
  clip-path: inset(0 9px round 8px);
  background: #e4e8ef;
  pointer-events: none;
}
.effort-slider-fill {
  position: absolute;
  inset: 0;
  background: var(--effort-spectrum);
  clip-path: inset(0 calc(100% - var(--position)) 0 0);
}
.effort-slider-dot {
  position: absolute;
  top: 50%;
  width: 2px;
  height: 2px;
  border-radius: 50%;
  transform: translate(-50%, -50%);
  background: #a3b1c3;
  pointer-events: none;
  opacity: .8;
  transition: opacity 120ms ease;
}
.effort-slider-dot.passed { background: #fffd; }
.dragging .effort-slider-dot,
.keyboard-focus .effort-slider-dot { opacity: 1; }
.effort-slider-trail {
  position: absolute;
  top: 50%;
  height: 28px;
  border-radius: 50%;
  background: radial-gradient(ellipse at 85% 50%, rgba(255, 255, 255, 0.75), rgb(var(--effort-tint) / 0.48) 40%, transparent 72%);
  filter: blur(1px);
  pointer-events: none;
}
.effort-slider-trail::before, .effort-slider-trail::after {
  content: "";
  position: absolute;
  inset: 1px 5px 12px 0;
  border-radius: 50%;
  border-top: 1.5px solid rgba(255, 255, 255, 0.7);
  transform: rotate(-6deg);
}
.effort-slider-trail::after { inset: 12px 5px 1px 8px; border-top: 0; border-bottom: 1px solid rgba(255, 255, 255, 0.55); transform: rotate(7deg); }
.effort-slider-particle {
  position: absolute;
  border-radius: 50%;
  background: radial-gradient(circle at 30% 30%, #fff, rgba(255, 255, 255, 0.85) 35%, rgb(var(--effort-tint) / 0.5));
  box-shadow: 0 0 3px rgba(255, 255, 255, 0.5);
  pointer-events: none;
}
.effort-slider-thumb {
  position: absolute;
  top: 50%;
  height: 40px;
  transform-origin: var(--island-pivot) center;
}
.effort-island {
  /* 展开时两端分别向内延伸，拖动的抓取点不随玻璃外沿改变。 */
  position: absolute;
  top: 50%;
  left: var(--island-pivot);
  transform: translate(calc(-1 * var(--island-pivot)), -50%);
  display: grid;
  place-items: center;
  width: 100%;
  height: 32px;
  overflow: hidden;
  border-radius: 999px;
  background: rgb(240 250 255 / 8%);
  backdrop-filter: blur(1px) saturate(135%);
  box-shadow:
    0 0 0 .65px rgb(54 85 128 / 31%),
    0 1.5px 2px rgb(28 52 86 / 24%),
    0 5px 9px -3px rgb(54 78 125 / 18%),
    0 5px 9px -5px rgb(var(--effort-tint) / 52%);
  transition: width 330ms cubic-bezier(.24, 1.44, .45, 1), height 280ms cubic-bezier(.22, 1.42, .46, 1);
}
@media (hover: hover) {
  .effort-slider:not(.disabled, .dragging, .keyboard-focus) .effort-slider-thumb:hover .effort-island {
    width: calc(100% + 4px);
    height: 36px;
  }
}
.dragging .effort-island,
.keyboard-focus .effort-island {
  width: 80px;
  height: 38px;
}
/* 透镜内沿用轨道的坐标系，在抓取点周围放大并逐渐融入弧面边缘。 */
.effort-lens {
  position: absolute;
  inset: 0;
  mask-image: radial-gradient(ellipse 67% 29%, #000 46%, #000e 66%, transparent 83%);
  pointer-events: none;
}
.effort-lens-image {
  position: absolute;
  top: 50%;
  left: var(--island-pivot);
  width: 100cqi;
  height: 100%;
  background: #d9e6f5;
  transform-origin: var(--position) center;
  transform: translate(calc(-1 * var(--island-pivot) + var(--lens-offset)), -50%) scaleX(1.28);
  filter: saturate(1.12);
}
.effort-lens-image .effort-slider-fill {
  clip-path: none;
  mask-image: linear-gradient(90deg, #000 calc(var(--position) - 10px), transparent calc(var(--position) + 4px));
}
.effort-island::before,
.effort-island::after {
  content: "";
  position: absolute;
  inset: 0;
  border-radius: inherit;
  pointer-events: none;
  z-index: 1;
}
.effort-island::before {
  background:
    radial-gradient(ellipse 42% 25% at 46% 13%, #fff8, transparent),
    radial-gradient(ellipse 48% 9% at 58% 87%, #fff 4%, transparent 92%),
    linear-gradient(120deg, transparent calc(var(--shine) - 23%), #ffffffa0 calc(var(--shine) - 10%), #ffffff29 calc(var(--shine) + 5%), transparent calc(var(--shine) + 8%)),
    linear-gradient(to bottom, #6090b93d, #ffffff3b 18%, transparent 42%, #ffffff0a 61%, #6093e433 85%, #fff8);
  box-shadow:
    inset 0 0 0 1px #ffffffab,
    inset 0 2px 2px rgb(22 74 153 / 32%),
    inset 0 -2px 2px rgb(33 63 136 / 45%),
    inset 3px 0 1px #ffffff99,
    inset -3px 0 1px #ffffffad;
}
.effort-island::after {
  padding: 1px;
  background: conic-gradient(from -30deg, #fff, #fff9 50deg, #3868a263 85deg, #fff 133deg 171deg, #fff5 198deg, #475e964d 232deg, #fff 305deg);
  mask: linear-gradient(#000 0 0) content-box, linear-gradient(#000 0 0);
  mask-composite: exclude;
}
.effort-glint {
  position: absolute;
  inset: 2.5px;
  z-index: 2;
  border-radius: inherit;
  border: 2px solid white;
  mask-image: linear-gradient(134deg, #000 10%, #000d 17%, transparent 30%, transparent 68%, #000 88%);
  pointer-events: none;
}
.effort-island-value {
  z-index: 2;
  width: min(100%, 64px);
  min-width: 0;
  padding-block: 6px;
  text-align: center;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: #122f53;
  font-size: 12px;
  font-weight: 500;
  line-height: 1.4;
  letter-spacing: .04em;
  -webkit-text-stroke: .25px;
  text-shadow: 0 1px 2px white, 0 0 6px white, 0 0 8px white;
  pointer-events: none;
}
.luminous {
  --effort-accent: #7551fb;
  --effort-spectrum: linear-gradient(90deg, #36caff, #357bfc 25%, var(--effort-accent) 62%, #a77aff);
  background:
    radial-gradient(ellipse 66px 43px at var(--position) 67%, color-mix(in srgb, var(--effort-accent) 22%, transparent), transparent),
    linear-gradient(110deg, #eff9ffac, color-mix(in srgb, var(--effort-accent) 6%, white));
}
.effort-slider[data-energy="xhigh"] { --effort-accent: #a04bff; }
.effort-slider[data-energy="max"] { --effort-accent: #bd48f2; }
.effort-slider[data-energy="ultra"], .peak[data-energy="max"] {
  --effort-accent: #bb4dea;
  --effort-spectrum: linear-gradient(90deg, #38baff, #5158ff 33%, #8e43fc 58%, #f162bc 89%, #ffb572);
}
.luminous .effort-slider-track::before {
  content: "";
  position: absolute;
  left: 9px;
  top: calc(50% - 4px);
  width: calc(var(--position) - 9px);
  height: 8px;
  background: var(--effort-spectrum);
  filter: blur(5px);
  opacity: .47;
}
.luminous .effort-slider-rail .effort-slider-fill::after {
  content: "";
  position: absolute;
  inset: 0 auto 0 0;
  width: var(--position);
  background: linear-gradient(105deg, transparent 22%, #77f9ff80 42%, #fffc 50%, #ccbeff99 57%, transparent 73%);
  transform: translateX(-12%);
}
.luminous .effort-island {
  background: color-mix(in srgb, var(--effort-accent) 6%, transparent);
  box-shadow:
    0 0 0 .8px color-mix(in srgb, var(--effort-accent) 50%, transparent),
    0 2px 3px #35256838,
    0 4px 14px -3px color-mix(in srgb, var(--effort-accent) 65%, transparent);
}
.luminous .effort-lens-image {
  background: color-mix(in srgb, var(--effort-accent) 21%, white);
}
.luminous .effort-island-value { color: #271343; }
.effort-sparks {
  position: absolute;
  inset: 0 auto 0 9px;
  width: calc(var(--position) - 34px);
  filter: drop-shadow(0 0 3px color-mix(in srgb, var(--effort-accent) 52%, transparent));
  pointer-events: none;
}
.effort-sparks i, .peak .effort-slider-thumb::after {
  position: absolute;
  width: 7px;
  height: 9px;
  background: var(--effort-accent);
  clip-path: polygon(50% 0, 62% 32%, 70% 41%, 100% 50%, 70% 59%, 62% 68%, 50% 100%, 38% 68%, 30% 59%, 0 50%, 30% 41%, 38% 32%);
}
.effort-sparks i:first-child { top: 9%; left: 24%; background: #3eacfa; }
.effort-sparks i:nth-child(2) { bottom: 10%; left: 48%; }
.effort-sparks i:last-child { top: 7%; right: 16%; width: 11px; height: 11px; }
.peak .effort-slider-thumb::after {
  content: "";
  top: 0;
  right: 3px;
  background: white;
  width: 10px;
  height: 13px;
  pointer-events: none;
}
@media (prefers-reduced-motion: no-preference) {
  .luminous:not(.disabled) .effort-slider-rail .effort-slider-fill::after {
    animation: effort-sweep 2.8s ease-in-out infinite;
  }
  .peak:not(.disabled) .effort-sparks i,
  .peak:not(.disabled) .effort-slider-thumb::after {
    animation: effort-glimmer 2.4s ease-in-out infinite;
  }
  .peak:not(.disabled) .effort-sparks i:nth-child(2) { animation-delay: -.7s; }
  .peak:not(.disabled) .effort-sparks i:last-child { animation-delay: -1.5s; }
  @keyframes effort-sweep {
    from { transform: translateX(-76%); }
    85%, to { transform: translateX(78%); }
  }
  @keyframes effort-glimmer {
    0%, 100% { opacity: .32; transform: translateY(1px) scale(.66) rotate(-12deg); }
    48% { opacity: 1; transform: translateY(-1px) scale(1.06) rotate(8deg); }
  }
}
@media (prefers-reduced-transparency: reduce), (forced-colors: active) {
  .effort-slider .effort-island { background: Canvas; border: 1px solid CanvasText; box-sizing: border-box; backdrop-filter: none; }
  .effort-lens, .effort-glint, .effort-island::before, .effort-island::after { display: none; }
  .effort-slider .effort-island-value { color: CanvasText; text-shadow: none; }
}
@media (prefers-reduced-motion: reduce) {
  .effort-slider *, .effort-slider *::before, .effort-slider *::after { animation: none !important; transition: none !important; }
  .effort-slider-trail, .effort-slider-particle { display: none; }
  .effort-slider-thumb { transform: translate(-50%, -50%) !important; }
}
</style>
