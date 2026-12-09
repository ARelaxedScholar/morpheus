/* Morpheus WebGPU hero renderer.
 *
 * Replaces the per-frame Canvas2D / WebGL work with GPU-resident buffers and
 * shader-driven animation. The two DOM canvases stay in place so the wordmark
 * continues to sit between the cosmic entity and the particle hand:
 *
 *   #morpheus-entity-canvas  -> tendrils, halo, baked body/eyes, rim dust
 *   #morpheus-canvas         -> sculpted hand, 4D pentachoron, ribbons, motes
 *
 * Everything that used to be rebuilt or re-stroked in JavaScript each frame
 * (thousands of point positions, gradients, fillStyle strings) is now driven by
 * a handful of uniforms. CPU cost is one uniform write and ~15 draw calls.
 */

const TENDRILL_STEPS = 16;
const ENTITY_MSAA = 1;

const sourceOver = {
  color: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
  alpha: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
};
const additive = {
  color: { srcFactor: "one", dstFactor: "one", operation: "add" },
  alpha: { srcFactor: "one", dstFactor: "one", operation: "add" },
};

const entityShader = /* wgsl */ `
struct EntityU {
  res: vec4f,      // width, height, S, time
  origin: vec4f,   // baseCx, baseCy, bodyDx, bodyDy
  tendril: vec4f,  // tendrilDx, tendrilDy, dpr, unused
  face: vec4f,     // faceDx, faceDy, glowX, glowY
  extra: vec4f,    // x = tendril pass (0 veil, 1 body)
};

struct Tendril {
  ox: f32, oy: f32, ang: f32, len: f32,
  w: f32, amp: f32, freq: f32, spd: f32,
  ph: f32, curl: f32, side: f32, pad: f32,
};

@group(0) @binding(0) var<uniform> EU: EntityU;
@group(0) @binding(1) var<uniform> T: array<Tendril, 12>;
@group(1) @binding(0) var bodySampler: sampler;
@group(1) @binding(1) var bodyTex: texture_2d<f32>;

const PI: f32 = 3.141592653589793;

fn quad_corner(vi: u32) -> vec2f {
  let x = select(-1.0, 1.0, vi == 1u || vi == 4u || vi == 5u);
  let y = select(-1.0, 1.0, vi == 2u || vi == 3u || vi == 5u);
  return vec2f(x, y);
}

fn to_ndc(px: vec2f) -> vec2f {
  return vec2f(px.x / EU.res.x * 2.0 - 1.0, 1.0 - px.y / EU.res.y * 2.0);
}

fn spine_point(tr: Tendril, f: f32) -> vec2f {
  let dx = cos(tr.ang);
  let dy = sin(tr.ang);
  let nx = -dy;
  let ny = dx;
  let time = EU.res.w;
  let S = EU.res.z;
  let wave = sin(f * PI * tr.freq - time * tr.spd * 2.0 + tr.ph) * tr.amp * S * pow(f, 1.2)
           + cos(f * PI * (tr.freq * 1.65) + time * tr.spd * 1.3 + tr.ph) * tr.amp * S * 0.26 * f * f;
  let tipCurl = pow(max(0.0, (f - 0.55) / 0.45), 2.1) * tr.curl * 0.055 * S;
  let arch = -sin(f * PI) * 0.024 * S;
  let ox = EU.tendril.x + tr.ox * S;
  let oy = EU.tendril.y + tr.oy * S;
  return vec2f(
    ox + dx * tr.len * S * f + nx * (wave + tipCurl),
    oy + dy * tr.len * S * f + ny * (wave + tipCurl) + arch
  );
}

fn spine_normal(tr: Tendril, f: f32) -> vec2f {
  let e = 0.02;
  let a = spine_point(tr, max(0.0, f - e));
  let b = spine_point(tr, min(1.0, f + e));
  let t = b - a;
  let l = max(length(t), 0.0001);
  return vec2f(-t.y / l, t.x / l);
}

struct TendrilOut {
  @builtin(position) pos: vec4f,
  @location(0) f: f32,
  @location(1) side: f32,
};

@vertex
fn vs_tendril(
  @location(0) f: f32,
  @location(1) side: f32,
  @builtin(instance_index) ii: u32,
) -> TendrilOut {
  let tr = T[ii % 12u];
  let p = spine_point(tr, f);
  let n = spine_normal(tr, f);
  var halfW = 0.0;
  if (EU.extra.x < 0.5) {
    // Soft atmospheric smoky outer veil
    halfW = tr.w * EU.res.z * 0.75 * pow(1.0 - f, 0.7);
  } else {
    // Graceful organic tapered ink wisp dissolving smoothly to a hairline tip
    halfW = tr.w * EU.res.z * 0.72 * pow(1.0 - f, 1.35);
  }
  var o: TendrilOut;
  o.pos = vec4f(to_ndc(p + n * (halfW * side)), 0.0, 1.0);
  o.f = f;
  o.side = side;
  return o;
}

@fragment
fn fs_tendril(in: TendrilOut) -> @location(0) vec4f {
  let f = clamp(in.f, 0.0, 1.0);
  var col = vec3f(0.0);
  var a = 0.0;
  if (EU.extra.x < 0.5) {
    if (f < 0.55) {
      let u = f / 0.55;
      col = mix(vec3f(116.0, 98.0, 200.0) / 255.0, vec3f(155.0, 138.0, 236.0) / 255.0, u);
      a = mix(0.08, 0.06, u);
    } else if (f < 0.85) {
      let u = (f - 0.55) / 0.30;
      col = mix(vec3f(155.0, 138.0, 236.0) / 255.0, vec3f(231.0, 246.0, 59.0) / 255.0, u);
      a = mix(0.06, 0.03, u);
    } else {
      let u = (f - 0.85) / 0.15;
      col = vec3f(231.0, 246.0, 59.0) / 255.0;
      a = mix(0.03, 0.0, u);
    }
    a *= 1.0 - pow(abs(in.side), 2.2);
  } else {
    if (f < 0.72) {
      let u = f / 0.72;
      col = mix(vec3f(8.0, 7.0, 15.0) / 255.0, vec3f(16.0, 13.0, 28.0) / 255.0, u);
      a = mix(0.84, 0.62, u);
    } else {
      let u = (f - 0.72) / 0.28;
      col = mix(vec3f(16.0, 13.0, 28.0) / 255.0, vec3f(196.0, 181.0, 253.0) / 255.0, u);
      a = mix(0.62, 0.0, u);
    }
    a *= 1.0 - pow(abs(in.side), 2.8);
  }
  return vec4f(col * a, a);
}

struct RimOut {
  @builtin(position) pos: vec4f,
  @location(0) f: f32,
};

@vertex
fn vs_rim(@location(0) f: f32, @builtin(instance_index) ii: u32) -> RimOut {
  let tr = T[ii % 12u];
  let p = spine_point(tr, clamp(f, 0.0, 1.0));
  let n = spine_normal(tr, clamp(f, 0.0, 1.0));
  let lit = select(-1.0, 1.0, tr.side > 0.0);
  let offset = n * lit * max(0.5, 0.475 * EU.tendril.z);
  var o: RimOut;
  o.pos = vec4f(to_ndc(p + offset), 0.0, 1.0);
  o.f = f;
  return o;
}

@fragment
fn fs_rim(in: RimOut) -> @location(0) vec4f {
  let f = clamp(in.f, 0.0, 1.0);
  var col = vec3f(196.0, 181.0, 253.0) / 255.0;
  var a = 0.0;
  if (f < 0.32) {
    a = mix(0.0, 0.24, f / 0.32);
  } else if (f < 0.75) {
    let u = (f - 0.32) / 0.43;
    col = mix(vec3f(196.0, 181.0, 253.0) / 255.0, vec3f(231.0, 246.0, 59.0) / 255.0, u);
    a = mix(0.24, 0.16, u);
  } else {
    a = mix(0.16, 0.0, (f - 0.75) / 0.25);
  }
  return vec4f(col * a, a);
}

struct HaloOut {
  @builtin(position) pos: vec4f,
  @location(0) px: vec2f,
};

@vertex
fn vs_halo(@builtin(vertex_index) vi: u32) -> HaloOut {
  let c = quad_corner(vi);
  var o: HaloOut;
  o.pos = vec4f(c, 0.0, 1.0);
  o.px = vec2f((c.x * 0.5 + 0.5) * EU.res.x, (0.5 - c.y * 0.5) * EU.res.y);
  return o;
}

@fragment
fn fs_halo(in: HaloOut) -> @location(0) vec4f {
  let d = length(in.px - EU.face.zw);
  let r0 = 0.03 * EU.res.z;
  let span = max(0.53 * EU.res.z, 0.0001);
  let u = clamp((d - r0) / span, 0.0, 1.0);
  var col = vec3f(0.0);
  var a = 0.0;
  if (u < 0.32) {
    let v = u / 0.32;
    col = mix(vec3f(231.0, 246.0, 59.0) / 255.0, vec3f(196.0, 181.0, 253.0) / 255.0, v);
    a = mix(0.16, 0.13, v);
  } else if (u < 0.68) {
    let v = (u - 0.32) / 0.36;
    col = mix(vec3f(196.0, 181.0, 253.0) / 255.0, vec3f(92.0, 74.0, 168.0) / 255.0, v);
    a = mix(0.13, 0.045, v);
  } else {
    let v = (u - 0.68) / 0.32;
    col = mix(vec3f(92.0, 74.0, 168.0) / 255.0, vec3f(0.0), v);
    a = mix(0.045, 0.0, v);
  }
  return vec4f(col * a, a);
}

struct TexturedOut {
  @builtin(position) pos: vec4f,
  @location(0) uv: vec2f,
};

@vertex
fn vs_body(@builtin(vertex_index) vi: u32) -> TexturedOut {
  let c = quad_corner(vi);
  let shift = vec2f(EU.origin.z / EU.res.x * 2.0, -EU.origin.w / EU.res.y * 2.0);
  var o: TexturedOut;
  o.pos = vec4f(c + shift, 0.0, 1.0);
  o.uv = vec2f(c.x * 0.5 + 0.5, 0.5 - c.y * 0.5);
  return o;
}

@vertex
fn vs_eyes(@builtin(vertex_index) vi: u32) -> TexturedOut {
  let c = quad_corner(vi);
  let shift = vec2f(EU.face.x / EU.res.x * 2.0, -EU.face.y / EU.res.y * 2.0);
  var o: TexturedOut;
  o.pos = vec4f(c + shift, 0.0, 1.0);
  o.uv = vec2f(c.x * 0.5 + 0.5, 0.5 - c.y * 0.5);
  return o;
}

@fragment
fn fs_texture(in: TexturedOut) -> @location(0) vec4f {
  return textureSample(bodyTex, bodySampler, in.uv);
}

struct GlowOut {
  @builtin(position) pos: vec4f,
  @location(0) local: vec2f,
  @location(1) kind: f32,
  @location(2) pupil: vec2f,
};

@vertex
fn vs_eye_glow(
  @builtin(vertex_index) vi: u32,
  @builtin(instance_index) ii: u32,
) -> GlowOut {
  let c = quad_corner(vi);
  var o: GlowOut;
  if (ii == 2u) {
    // Chest eye concentric iris + pentachoron-tracking pupil clipped to almond socket
    let gx = EU.origin.x + EU.origin.z;
    let gy = EU.origin.y + EU.origin.w + 0.525 * EU.res.z;
    let halfW = 0.088 * EU.res.z;
    let halfH = 0.162 * EU.res.z;
    let px = vec2f(gx + c.x * halfW, gy + c.y * halfH);
    o.pos = vec4f(to_ndc(px), 0.0, 1.0);
    o.local = c;
    o.kind = 1.0;
    o.pupil = vec2f(EU.extra.y / max(halfW, 1.0), EU.extra.z / max(halfH, 1.0));
    return o;
  }
  let fx = EU.origin.x + EU.face.x;
  let fy = EU.origin.y + EU.face.y + 0.222 * EU.res.z;
  let sep = 0.039 * EU.res.z;
  let radius = 0.026 * EU.res.z * 2.35;
  let px = vec2f(fx + select(-sep, sep, ii == 1u), fy) + c * radius;
  o.pos = vec4f(to_ndc(px), 0.0, 1.0);
  o.local = c;
  o.kind = 0.0;
  o.pupil = vec2f(0.0);
  return o;
}

@fragment
fn fs_eye_glow(in: GlowOut) -> @location(0) vec4f {
  if (in.kind > 0.5) {
    // Vertical almond mask matching quadraticCurveTo(+-0.088*S, gy) -> (0, +-0.162*S)
    let ax = abs(in.local.x);
    let ay = abs(in.local.y);
    let maxX = max(0.0, (1.0 - ay * ay) * 0.50);
    if (ax > maxX) {
      discard;
    }
    let pulse = 0.88 + 0.12 * sin(EU.res.w * 1.8);
    // Aspect-corrected offset from tracking pupil in units of S
    let dp = vec2f((in.local.x - in.pupil.x) * 0.088, (in.local.y - in.pupil.y) * 0.162);
    let r = length(dp);
    let glow = exp(-r * r / (0.032 * 0.032)) * 0.42 * pulse;
    var ring = 0.0;
    for (var i: i32 = 1; i <= 4; i++) {
      let ri = f32(i) * 0.0155;
      let d = abs(r - ri);
      let w = smoothstep(0.0026, 0.0004, d);
      ring += w * select(0.28 - f32(i) * 0.045, 0.56, i == 1);
    }
    // Dark slit pupil cutout + bright glint
    let slit = length(vec2f(dp.x / 0.0068, dp.y / 0.0145));
    let slitMask = smoothstep(0.75, 1.15, slit);
    let glint = smoothstep(0.0040, 0.0008, length(dp - vec2f(0.0022, -0.0038))) * 0.88 * pulse;
    let acid = vec3f(231.0, 246.0, 59.0) / 255.0;
    let lav = vec3f(196.0, 181.0, 253.0) / 255.0;
    let col = mix(lav, acid, smoothstep(0.034, 0.008, r)) * (glow + ring * pulse) * slitMask
            + vec3f(0.97, 1.0, 0.74) * glint;
    let a = clamp((glow + ring * pulse) * slitMask + glint, 0.0, 1.0);
    return vec4f(col, a);
  }
  let d2 = dot(in.local, in.local);
  let mask = exp(-d2 * 4.0);
  let pulse = 0.5 + 0.5 * sin(EU.res.w * 2.1);
  let a = mask * 0.10 * pulse;
  return vec4f(vec3f(231.0, 246.0, 59.0) / 255.0 * a, a);
}

struct ParticleOut {
  @builtin(position) pos: vec4f,
  @location(0) color: vec3f,
  @location(1) alpha: f32,
  @location(2) local: vec2f,
};

@vertex
fn vs_particle(
  @location(0) a: vec4f, // zone, u, v, size
  @location(1) b: vec4f, // jitterX, jitterY, phase, warm
  @builtin(vertex_index) vi: u32,
) -> ParticleOut {
  let zone = i32(round(a.x));
  let u = a.y;
  let v = a.z;
  let size = a.w;
  let phase = b.z;
  let warm = b.w;
  let t = EU.res.w;
  let S = EU.res.z;
  let dpr = EU.tendril.z;
  let bx = EU.origin.x + EU.origin.z;
  let by = EU.origin.y + EU.origin.w;
  let shimmer = 0.62 + 0.38 * sin(t * 1.45 + phase);

  var px = 0.0;
  var py = 0.0;
  var alpha = 0.0;
  var col = vec3f(0.0);
  var sz = size * dpr;

  if (zone == 0) {
    let ca = cos(u);
    let sa = sin(u);
    let rx = select(0.098, 0.095 * (1.0 - sa * 0.32), sa > 0.0) * S * v;
    let ry = 0.123 * S * v;
    px = bx + ca * rx + b.x * S;
    py = by + 0.218 * S + sa * ry + b.y * S;
    let chinProx = max(0.0, sa);
    let rimSharp = pow(max(0.0, (v - 0.88) / 0.15), 1.4);
    alpha = (0.05 + rimSharp * 0.20 + chinProx * rimSharp * 0.22) * shimmer;
    col = vec3f(186.0 + chinProx * 48.0, 176.0 + chinProx * 68.0, 255.0 - chinProx * 115.0) / 255.0;
    sz = size * dpr;
  } else if (zone == 1) {
    let ax = abs(u);
    let topY = 0.332 + pow(ax, 1.38) * 0.175;
    let yNorm = topY + v * (0.34 - ax * 0.06);
    px = bx + u * (0.345 + v * 0.035) * S + b.x * S;
    py = by + yNorm * S + b.y * S;
    let edgeBoost = exp(-v * 6.5);
    let fadeOut = max(0.0, 1.0 - max(0.0, (yNorm - 0.52) / 0.22));
    let warmMix = min(1.0, v * 1.15 + ax * 0.35);
    alpha = (0.025 + edgeBoost * 0.24 + (1.0 - edgeBoost) * 0.065 * warmMix) * fadeOut * shimmer;
    col = vec3f(186.0 + warmMix * 46.0, 176.0 + warmMix * 70.0, 255.0 - warmMix * 192.0) / 255.0;
    sz = size * dpr * (0.75 + warmMix * 0.55);
  } else {
    let tr = T[u32(u) % 12u];
    let sp = spine_point(tr, min(1.08, v));
    px = sp.x + b.x * S;
    py = sp.y + b.y * S;
    alpha = (0.08 + 0.20 * pow(min(1.0, v), 1.4)) * shimmer;
    let gold = select(0.0, 1.0, warm > 0.65);
    col = mix(vec3f(198.0, 186.0, 255.0) / 255.0, vec3f(231.0, 246.0, 59.0) / 255.0, gold);
    sz = size * dpr;
  }

  let c = quad_corner(vi);
  var o: ParticleOut;
  o.pos = vec4f(to_ndc(vec2f(px, py) + c * sz), 0.0, 1.0);
  o.color = col;
  o.alpha = alpha;
  o.local = c;
  return o;
}

@fragment
fn fs_particle(in: ParticleOut) -> @location(0) vec4f {
  let r = length(in.local);
  let mask = 1.0 - smoothstep(0.65, 1.0, r);
  let a = in.alpha * mask;
  return vec4f(in.color * a, a);
}
`;

const dioramaShader = /* wgsl */ `
struct DirU {
  res: vec4f,    // width, height, dpr, time
  cam: vec4f,    // camYaw, camPitch, scroll, aspect
  ptr: vec4f,    // ptrX, ptrY, ptrActive, unused
  penta: vec4f,  // centerX, centerY, centerZ, unused
  rot: vec4f,    // aXW, aYW, aXZ, aZW
};

@group(0) @binding(0) var<uniform> DU: DirU;

const PI: f32 = 3.141592653589793;

fn quad_corner(vi: u32) -> vec2f {
  let x = select(-1.0, 1.0, vi == 1u || vi == 4u || vi == 5u);
  let y = select(-1.0, 1.0, vi == 2u || vi == 3u || vi == 5u);
  return vec2f(x, y);
}

fn rot4(v: vec4f) -> vec4f {
  let cXW = cos(DU.rot.x);
  let sXW = sin(DU.rot.x);
  let cYW = cos(DU.rot.y);
  let sYW = sin(DU.rot.y);
  let cXZ = cos(DU.rot.z);
  let sXZ = sin(DU.rot.z);
  let cZW = cos(DU.rot.w);
  let sZW = sin(DU.rot.w);

  let x1 = v.x * cXW - v.w * sXW;
  let w1 = v.x * sXW + v.w * cXW;
  let y1 = v.y * cYW - w1 * sYW;
  let w2 = v.y * sYW + w1 * cYW;
  let x2 = x1 * cXZ - v.z * sXZ;
  let z1 = x1 * sXZ + v.z * cXZ;
  let z2 = z1 * cZW - w2 * sZW;
  let w3 = z1 * sZW + w2 * cZW;

  let p4 = 2.15 / (2.15 - w3);
  let x3 = x2 * p4;
  let y3 = y1 * p4 * cos(0.42) - z2 * p4 * sin(0.42);
  let z3 = y1 * p4 * sin(0.42) + z2 * p4 * cos(0.42);
  return vec4f(
    DU.penta.x + x3 * 0.44,
    DU.penta.y + y3 * 0.44,
    DU.penta.z + z3 * 0.44,
    w3
  );
}

struct Projected {
  ndc: vec2f,
  zView: f32,
};

fn project3(p: vec3f) -> Projected {
  var q = p;
  q.y -= DU.cam.z * 0.10;
  let yaw = DU.cam.x + sin(DU.res.w * 0.30) * 0.022;
  let pitch = DU.cam.y + DU.cam.z * 0.08;
  let pivot = vec3f(0.0, -0.22, -0.68);
  let rel = q - pivot;
  let cy = cos(yaw);
  let sy = sin(yaw);
  let cp = cos(pitch);
  let sp = sin(pitch);
  let pr = vec3f(rel.x * cy + rel.z * sy, rel.y, -rel.x * sy + rel.z * cy);
  let p2 = vec3f(pr.x, pr.y * cp - pr.z * sp, pr.y * sp + pr.z * cp) + pivot;
  let zView = 2.94 - p2.z;
  let portraitZoom = clamp(DU.cam.w * 1.12, 0.52, 1.0);
  let fovScale = 1.48 * portraitZoom;
  var ndc = vec2f(p2.x / (zView * DU.cam.w), p2.y / zView) * fovScale;
  ndc.y += mix(0.20, 0.04, smoothstep(0.55, 1.0, DU.cam.w));
  return Projected(ndc, zView);
}

fn quad_ndc(ndc: vec2f, sizePx: f32, vi: u32) -> vec2f {
  let c = quad_corner(vi);
  return ndc + vec2f(c.x * sizePx / DU.res.x, c.y * sizePx / DU.res.y);
}

struct HandOut {
  @builtin(position) pos: vec4f,
  @location(0) color: vec3f,
  @location(1) alpha: f32,
  @location(2) soft: f32,
  @location(3) local: vec2f,
};

@vertex
fn vs_hand(
  @location(0) aPos: vec3f,
  @location(1) aNorm: vec3f,
  @location(2) aMeta: vec3f,
  @builtin(vertex_index) vi: u32,
) -> HandOut {
  let t = DU.res.w;
  let isAura = step(0.5, aMeta.x);
  let isArm = select(0.0, 1.0, aMeta.x < -0.0005);
  let armFade = clamp(-aMeta.x, 0.0, 1.0);
  var p = aPos;
  let n = aNorm;

  let breathe = sin(t * 0.72 + aMeta.y) * 0.0030;
  p += n * breathe;
  p.y += sin(t * 0.65) * 0.012 - DU.cam.z * 0.18;

  let yaw = DU.cam.x + sin(t * 0.30) * 0.022;
  let pitch = DU.cam.y + DU.cam.z * 0.08;
  let pivot = vec3f(0.0, -0.22, -0.68);
  let rel = p - pivot;
  let cy = cos(yaw);
  let sy = sin(yaw);
  let cp = cos(pitch);
  let sp = sin(pitch);
  let pr = vec3f(rel.x * cy + rel.z * sy, rel.y, -rel.x * sy + rel.z * cy);
  let p2 = vec3f(pr.x, pr.y * cp - pr.z * sp, pr.y * sp + pr.z * cp) + pivot;

  let nr = vec3f(n.x * cy + n.z * sy, n.y, -n.x * sy + n.z * cy);
  let n2 = normalize(vec3f(nr.x, nr.y * cp - nr.z * sp, nr.y * sp + nr.z * cp));

  let zView = 2.94 - p2.z;
  let portraitZoom = clamp(DU.cam.w * 1.12, 0.52, 1.0);
  let fovScale = 1.48 * portraitZoom;
  var ndc = vec2f(p2.x / (zView * DU.cam.w), p2.y / zView) * fovScale;
  ndc.y += mix(0.20, 0.04, smoothstep(0.55, 1.0, DU.cam.w));

  let toPtr = ndc - DU.ptr.xy;
  let toPtrScaled = vec2f(toPtr.x * DU.cam.w, toPtr.y);
  let ptrDist = length(toPtrScaled);
  let repel = (1.0 - smoothstep(0.0, 0.20, ptrDist)) * DU.ptr.z;
  if (ptrDist > 0.0005 && repel > 0.0) {
    let dir = toPtrScaled / ptrDist;
    ndc += vec2f(dir.x / DU.cam.w, dir.y) * (repel * repel * 0.15);
  }

  let toPenta = DU.penta.xyz - aPos;
  let pentaDist = length(toPenta);
  let pentaLit = clamp(dot(aNorm, normalize(toPenta)), 0.0, 1.0) * exp(-pentaDist * mix(0.72, 0.44, isArm));
  let fresnel = pow(1.0 - clamp(abs(n2.z), 0.0, 1.0), 1.50);
  let frontFill = clamp(dot(n2, normalize(vec3f(0.0, 0.25, 0.97))), 0.0, 1.0);
  let frontFace = smoothstep(-0.35, 0.25, n2.z);

  let iceWhite = vec3f(0.99, 0.98, 1.00);
  let lavender = vec3f(0.76, 0.68, 1.00);
  let shadowViolet = vec3f(0.30, 0.24, 0.56);
  let acidGold = vec3f(0.92, 0.97, 0.30);

  let wristFade = smoothstep(-0.20, 0.04, aPos.z);
  let surfFade = mix(wristFade, armFade * 0.90, isArm);
  let auraFade = smoothstep(-1.18, 0.08, aPos.z);

  var baseCol = mix(shadowViolet, lavender, clamp(frontFill * 0.48 + pentaLit * 0.85, 0.0, 1.0));
  baseCol = mix(baseCol, iceWhite, clamp(pentaLit * 0.88 + fresnel * 0.44, 0.0, 1.0));
  baseCol = mix(baseCol, mix(iceWhite, acidGold, 0.44), pentaLit * pentaLit * 0.66);
  baseCol = mix(baseCol, mix(shadowViolet, lavender, 0.80), isArm * 0.26);

  let handAlpha = (0.068 + frontFill * 0.095 + fresnel * 0.245 + pentaLit * 0.305)
                * (0.48 + 0.52 * frontFace) * surfFade * 1.75;
  let auraAlpha = (0.028 + pentaLit * 0.065) * auraFade;

  var ptSize = (0.90 + aMeta.z * 0.72 + fresnel * 0.34) * DU.res.z * (2.55 / zView) * portraitZoom;
  if (isAura > 0.5) {
    ptSize = (3.2 + aMeta.z * 3.4) * DU.res.z * (2.55 / zView) * portraitZoom;
  }
  ptSize = clamp(ptSize, 1.0, 22.0 * DU.res.z);

  var o: HandOut;
  o.pos = vec4f(quad_ndc(ndc, ptSize, vi), 0.0, 1.0);
  o.color = baseCol;
  o.alpha = mix(handAlpha, auraAlpha, isAura) * (1.0 - repel * 0.28);
  o.soft = isAura;
  o.local = quad_corner(vi);
  return o;
}

@fragment
fn fs_hand(in: HandOut) -> @location(0) vec4f {
  let r2 = dot(in.local, in.local) * 0.25;
  if (r2 > 0.25) {
    discard;
  }
  let mask = select(
    1.0 - smoothstep(0.03, 0.25, r2),
    exp(-r2 * 14.0),
    in.soft > 0.5
  );
  let a = mask * in.alpha;
  return vec4f(in.color * a, a);
}

struct LineOut {
  @builtin(position) pos: vec4f,
  @location(0) color: vec4f,
};

@vertex
fn vs_line(@location(0) v4: vec4f) -> LineOut {
  let p3 = rot4(v4);
  let wa = clamp((p3.w + 1.0) * 0.5, 0.0, 1.0);
  var o: LineOut;
  o.pos = vec4f(project3(p3.xyz).ndc, 0.0, 1.0);
  o.color = vec4f(0.78 + wa * 0.16, 0.72 + wa * 0.25, 0.99 - wa * 0.52, 0.24 + wa * 0.54);
  return o;
}

@fragment
fn fs_line(in: LineOut) -> @location(0) vec4f {
  return vec4f(in.color.rgb * in.color.a, in.color.a);
}

struct PointOut {
  @builtin(position) pos: vec4f,
  @location(0) color: vec3f,
  @location(1) alpha: f32,
  @location(2) local: vec2f,
};

@fragment
fn fs_point(in: PointOut) -> @location(0) vec4f {
  let r2 = dot(in.local, in.local) * 0.25;
  if (r2 > 0.25) {
    discard;
  }
  let core = exp(-r2 * 18.0);
  let halo = (1.0 - smoothstep(0.0, 0.25, r2)) * 0.45;
  let a = (core + halo) * in.alpha;
  return vec4f(in.color * a, a);
}

@vertex
fn vs_sample(
  @location(0) a4A: vec4f,
  @location(1) a4B: vec4f,
  @location(2) a4C: vec4f,
  @location(3) aBary: vec4f,
  @location(4) aJitter: vec4f,
  @location(5) aMisc: vec4f,
  @builtin(vertex_index) vi: u32,
) -> PointOut {
  let pA = rot4(a4A);
  let pB = rot4(a4B);
  let pC = rot4(a4C);
  let p3 = vec4f(
    pA.x * aBary.x + pB.x * aBary.y + pC.x * aBary.z,
    pA.y * aBary.x + pB.y * aBary.y + pC.y * aBary.z,
    pA.z * aBary.x + pB.z * aBary.y + pC.z * aBary.z,
    pA.w * aBary.x + pB.w * aBary.y + pC.w * aBary.z
  );
  let wn = clamp((p3.w + 1.0) * 0.5, 0.0, 1.0);
  let shimmer = 0.8 + 0.2 * sin(DU.res.w * 2.6 + aMisc.y);
  let kind = i32(round(aMisc.z));

  var col = vec3f(0.0);
  var alpha = 0.0;
  var size = 0.0;
  if (kind == 2) {
    col = vec3f(0.94, 0.98, 0.36 + (1.0 - wn) * 0.58);
    alpha = (0.48 + wn * 0.46) * shimmer;
    size = aMisc.x * (2.6 + wn * 2.2);
  } else if (kind == 0) {
    col = vec3f(0.82 + wn * 0.14, 0.78 + wn * 0.19, 1.0 - wn * 0.54);
    alpha = (0.34 + wn * 0.54) * shimmer;
    size = aMisc.x * (1.8 + wn * 1.1);
  } else {
    col = vec3f(0.78 + wn * 0.14, 0.72 + wn * 0.22, 1.0 - wn * 0.28);
    alpha = (0.14 + wn * 0.20) * shimmer;
    size = aMisc.x * 1.65;
  }

  let pr = project3(vec3f(p3.x + aJitter.x, p3.y + aJitter.y, p3.z + aJitter.z));
  let ptSize = clamp(size * DU.res.z * (2.5 / pr.zView), 1.2, 22.0 * DU.res.z);

  var o: PointOut;
  o.pos = vec4f(quad_ndc(pr.ndc, ptSize, vi), 0.0, 1.0);
  o.color = col;
  o.alpha = alpha;
  o.local = quad_corner(vi);
  return o;
}

@vertex
fn vs_ribbon(
  @location(0) aRib: vec4f, // theta, speed, radius, spreadY
  @location(1) aMisc: vec4f, // size, phase, band, unused
  @builtin(vertex_index) vi: u32,
) -> PointOut {
  let t = DU.res.w;
  let ang = aRib.x + t * aRib.y;
  let rad = aRib.z + sin(ang * 3.0 + t * 1.4) * 0.024;
  let lx = cos(ang) * rad;
  let lz = sin(ang) * rad;
  let ly = aRib.w + sin(ang * 2.0 + aMisc.y) * 0.03;

  var rx = 0.0;
  var ry = 0.0;
  var rz = 0.0;
  let band = i32(round(aMisc.z));
  if (band == 0) {
    rx = lx;
    ry = ly * 0.94 - lz * 0.34 - 0.05;
    rz = ly * 0.34 + lz * 0.94;
  } else if (band == 1) {
    rx = lx * 0.92 + ly * 0.2;
    ry = ly * 0.86 + lz * 0.51;
    rz = -ly * 0.51 + lz * 0.86;
  } else {
    rx = lx * 0.72 - ly * 0.69;
    ry = lx * 0.69 + ly * 0.72;
    rz = lz;
  }

  let pulse = 0.65 + 0.35 * sin(ang * 2.0 - t * 2.2 + aMisc.y);
  let frontBoost = max(0.25, min(1.0, (rz + 0.65) / 1.15));

  var col = vec3f(0.0);
  var alpha = 0.0;
  if (band == 0) {
    col = vec3f(0.87, 0.80, 1.00);
    alpha = 0.56 * pulse * frontBoost;
  } else if (band == 1) {
    col = vec3f(0.91, 0.96, 0.38);
    alpha = 0.46 * pulse * frontBoost;
  } else {
    col = vec3f(0.94, 0.93, 1.00);
    alpha = 0.34 * pulse * frontBoost;
  }

  let p3 = vec3f(DU.penta.x + rx, DU.penta.y + ry, DU.penta.z + rz);
  let pr = project3(p3);
  let size = aMisc.x * (1.25 + frontBoost * 0.9);
  let ptSize = clamp(size * DU.res.z * (2.5 / pr.zView), 1.2, 22.0 * DU.res.z);

  var o: PointOut;
  o.pos = vec4f(quad_ndc(pr.ndc, ptSize, vi), 0.0, 1.0);
  o.color = col;
  o.alpha = alpha;
  o.local = quad_corner(vi);
  return o;
}

@vertex
fn vs_mote(
  @location(0) aMote: vec4f, // angle, radius, speed, offset
  @location(1) aMisc: vec4f, // size, unused, unused, unused
  @builtin(vertex_index) vi: u32,
) -> PointOut {
  let t = DU.res.w;
  let prog = fract(t * aMote.z + aMote.w);
  let ang = aMote.x + prog * 1.9 + t * 0.18;
  let rad = aMote.y * (1.0 - prog * 0.45);
  let mx = DU.penta.x + cos(ang) * rad * 0.72;
  let mz = DU.penta.z + sin(ang) * rad * 0.60;
  let my = -0.68 + prog * (DU.penta.y + 0.68 + 0.34);
  let fade = sin(prog * PI);

  let p3 = vec3f(mx, my, mz);
  let pr = project3(p3);
  let size = aMisc.x * 1.65;
  let ptSize = clamp(size * DU.res.z * (2.5 / pr.zView), 1.2, 22.0 * DU.res.z);

  var o: PointOut;
  o.pos = vec4f(quad_ndc(pr.ndc, ptSize, vi), 0.0, 1.0);
  o.color = vec3f(0.88, 0.92, 0.56 + (1.0 - prog) * 0.40);
  o.alpha = fade * 0.34;
  o.local = quad_corner(vi);
  return o;
}
`;

function createBuffer(device, data, usage) {
  const buf = device.createBuffer({
    size: Math.max(4, data.byteLength),
    usage: usage | GPUBufferUsage.COPY_DST,
    mappedAtCreation: false,
  });
  device.queue.writeBuffer(buf, 0, data);
  return buf;
}

export async function createGpuScene(config) {
  if (!navigator.gpu) throw new Error("WebGPU is not supported");

  const adapter = await navigator.gpu.requestAdapter({ powerPreference: "high-performance" });
  if (!adapter) throw new Error("No suitable WebGPU adapter");

  const device = await adapter.requestDevice();
  device.addEventListener?.("uncapturederror", (event) => {
    console.error("WebGPU uncaptured error:", event.error?.message || event.error);
  });
  device.lost.then((info) => {
    if (info.reason !== "destroyed") config.onError?.(info);
  });

  const format = navigator.gpu.getPreferredCanvasFormat();

  const entityModule = device.createShaderModule({ code: entityShader });
  const dioramaModule = device.createShaderModule({ code: dioramaShader });

  async function checkModule(module, name) {
    if (typeof module.getCompilationInfo !== "function") return;
    const info = await module.getCompilationInfo();
    const errors = info.messages.filter((m) => m.type === "error");
    if (errors.length) {
      throw new Error(`${name} shader: ` + errors
        .map((m) => `${m.lineNum}:${m.linePos} ${m.message}`)
        .join("; "));
    }
  }
  await checkModule(entityModule, "entity");
  await checkModule(dioramaModule, "diorama");

  const entityUniformLayout = device.createBindGroupLayout({
    entries: [
      {
        binding: 0,
        visibility: GPUShaderStage.VERTEX | GPUShaderStage.FRAGMENT,
        buffer: { type: "uniform" },
      },
      {
        binding: 1,
        visibility: GPUShaderStage.VERTEX,
        buffer: { type: "uniform" },
      },
    ],
  });
  const entityPipelineLayout = device.createPipelineLayout({
    bindGroupLayouts: [entityUniformLayout],
  });

  const textureLayout = device.createBindGroupLayout({
    entries: [
      { binding: 0, visibility: GPUShaderStage.FRAGMENT, sampler: { type: "filtering" } },
      { binding: 1, visibility: GPUShaderStage.FRAGMENT, texture: { sampleType: "float" } },
    ],
  });
  const texturedPipelineLayout = device.createPipelineLayout({
    bindGroupLayouts: [entityUniformLayout, textureLayout],
  });

  const dirUniformLayout = device.createBindGroupLayout({
    entries: [
      {
        binding: 0,
        visibility: GPUShaderStage.VERTEX | GPUShaderStage.FRAGMENT,
        buffer: { type: "uniform" },
      },
    ],
  });
  const dirPipelineLayout = device.createPipelineLayout({
    bindGroupLayouts: [dirUniformLayout],
  });

  // ---- Entity uniforms -----------------------------------------------------
  const entityUniformVeil = device.createBuffer({
    size: 80,
    usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
  });
  const entityUniformBody = device.createBuffer({
    size: 80,
    usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
  });

  const tendrilUniformData = new Float32Array(12 * 12);
  for (let i = 0; i < 12; i++) {
    const tr = config.tendrils[i];
    tendrilUniformData.set(
      [tr.ox, tr.oy, tr.ang, tr.len, tr.w, tr.amp, tr.freq, tr.spd, tr.ph, tr.curl, tr.side, 0],
      i * 12
    );
  }
  const tendrilUniform = createBuffer(device, tendrilUniformData, GPUBufferUsage.UNIFORM);

  const entityBindGroupVeil = device.createBindGroup({
    layout: entityUniformLayout,
    entries: [
      { binding: 0, resource: { buffer: entityUniformVeil } },
      { binding: 1, resource: { buffer: tendrilUniform } },
    ],
  });
  const entityBindGroupBody = device.createBindGroup({
    layout: entityUniformLayout,
    entries: [
      { binding: 0, resource: { buffer: entityUniformBody } },
      { binding: 1, resource: { buffer: tendrilUniform } },
    ],
  });

  // ---- Entity geometry -----------------------------------------------------
  const tendrilVerts = new Float32Array((TENDRILL_STEPS + 1) * 2 * 2);
  const tendrilIndices = new Uint16Array(TENDRILL_STEPS * 6);
  for (let s = 0; s <= TENDRILL_STEPS; s++) {
    const f = s / TENDRILL_STEPS;
    const i = s * 4;
    tendrilVerts[i] = f;
    tendrilVerts[i + 1] = 1;
    tendrilVerts[i + 2] = f;
    tendrilVerts[i + 3] = -1;
  }
  for (let s = 0; s < TENDRILL_STEPS; s++) {
    const i = s * 6;
    const a = s * 2;
    tendrilIndices[i] = a;
    tendrilIndices[i + 1] = a + 1;
    tendrilIndices[i + 2] = a + 2;
    tendrilIndices[i + 3] = a + 1;
    tendrilIndices[i + 4] = a + 3;
    tendrilIndices[i + 5] = a + 2;
  }

  const tendrilVertexBuf = createBuffer(device, tendrilVerts, GPUBufferUsage.VERTEX);
  const tendrilIndexBuf = createBuffer(device, tendrilIndices, GPUBufferUsage.INDEX);

  const rimVerts = new Float32Array(TENDRILL_STEPS * 2);
  for (let s = 0; s < TENDRILL_STEPS; s++) {
    rimVerts[s * 2] = s / TENDRILL_STEPS;
    rimVerts[s * 2 + 1] = (s + 1) / TENDRILL_STEPS;
  }
  const rimVertexBuf = createBuffer(device, rimVerts, GPUBufferUsage.VERTEX);

  const particleData = new Float32Array(config.entityParticles.length * 8);
  config.entityParticles.forEach((p, i) => {
    particleData.set([p.zone, p.u, p.v, p.size, p.jitterX, p.jitterY, p.phase, p.warm], i * 8);
  });
  const particleBuf = createBuffer(device, particleData, GPUBufferUsage.VERTEX);
  const particleCount = config.entityParticles.length;

  // ---- Diorama uniforms ----------------------------------------------------
  const dirUniform = device.createBuffer({
    size: 80,
    usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
  });
  const dirBindGroup = device.createBindGroup({
    layout: dirUniformLayout,
    entries: [{ binding: 0, resource: { buffer: dirUniform } }],
  });

  // ---- Diorama geometry ----------------------------------------------------
  const lineVerts = new Float32Array(config.pentaEdges.length * 2 * 4);
  config.pentaEdges.forEach(([a, b], i) => {
    lineVerts.set([...config.pentaVerts4D[a], ...config.pentaVerts4D[b]], i * 8);
  });
  const lineBuf = createBuffer(device, lineVerts, GPUBufferUsage.VERTEX);

  const sampleData = new Float32Array(config.pentaSamples.length * 24);
  config.pentaSamples.forEach((s, i) => {
    const o = i * 24;
    sampleData.set(config.pentaVerts4D[s.a], o);
    sampleData.set(config.pentaVerts4D[s.b], o + 4);
    sampleData.set(config.pentaVerts4D[s.c], o + 8);
    sampleData.set([s.u, s.v, s.w, 0], o + 12);
    sampleData.set([s.jitter[0], s.jitter[1], s.jitter[2], 0], o + 16);
    sampleData.set([s.size, s.phase, s.kind, 0], o + 20);
  });
  const sampleBuf = createBuffer(device, sampleData, GPUBufferUsage.VERTEX);

  const ribbonData = new Float32Array(config.ribbons.length * 8);
  config.ribbons.forEach((r, i) => {
    ribbonData.set([r.theta, r.speed, r.radius, r.spreadY, r.size, r.phase, r.band, 0], i * 8);
  });
  const ribbonBuf = createBuffer(device, ribbonData, GPUBufferUsage.VERTEX);

  const moteData = new Float32Array(config.motes.length * 8);
  config.motes.forEach((m, i) => {
    moteData.set([m.angle, m.radius, m.speed, m.offset, m.size, 0, 0, 0], i * 8);
  });
  const moteBuf = createBuffer(device, moteData, GPUBufferUsage.VERTEX);

  // ---- Hand buffers --------------------------------------------------------
  let handPosBuf = null;
  let handNormBuf = null;
  let handMetaBuf = null;
  let handSurfCount = 0;
  let handCount = 0;

  function uploadHand(cloud) {
    if (handPosBuf) handPosBuf.destroy();
    if (handNormBuf) handNormBuf.destroy();
    if (handMetaBuf) handMetaBuf.destroy();
    handPosBuf = createBuffer(device, cloud.pos, GPUBufferUsage.VERTEX);
    handNormBuf = createBuffer(device, cloud.norm, GPUBufferUsage.VERTEX);
    handMetaBuf = createBuffer(device, cloud.meta, GPUBufferUsage.VERTEX);
    handSurfCount = cloud.surfCount;
    handCount = cloud.count;
  }

  // ---- Pipelines -----------------------------------------------------------
  function pipeline(opts) {
    return device.createRenderPipeline({
      layout: opts.layout,
      vertex: {
        module: opts.module,
        entryPoint: opts.vs,
        buffers: opts.buffers || [],
      },
      fragment: {
        module: opts.module,
        entryPoint: opts.fs,
        targets: [{ format, blend: opts.blend }],
      },
      primitive: { topology: opts.topology || "triangle-list" },
      multisample: { count: opts.samples || 1 },
    });
  }

  const tendrilPipe = pipeline({
    layout: entityPipelineLayout,
    module: entityModule,
    vs: "vs_tendril",
    fs: "fs_tendril",
    blend: sourceOver,
    samples: ENTITY_MSAA,
    buffers: [{
      arrayStride: 8,
      stepMode: "vertex",
      attributes: [
        { shaderLocation: 0, offset: 0, format: "float32" },
        { shaderLocation: 1, offset: 4, format: "float32" },
      ],
    }],
  });
  const rimPipe = pipeline({
    layout: entityPipelineLayout,
    module: entityModule,
    vs: "vs_rim",
    fs: "fs_rim",
    topology: "line-list",
    blend: sourceOver,
    samples: ENTITY_MSAA,
    buffers: [{
      arrayStride: 4,
      stepMode: "vertex",
      attributes: [{ shaderLocation: 0, offset: 0, format: "float32" }],
    }],
  });
  const haloPipe = pipeline({
    layout: entityPipelineLayout,
    module: entityModule,
    vs: "vs_halo",
    fs: "fs_halo",
    blend: sourceOver,
    samples: ENTITY_MSAA,
  });
  const bodyPipe = pipeline({
    layout: texturedPipelineLayout,
    module: entityModule,
    vs: "vs_body",
    fs: "fs_texture",
    blend: sourceOver,
    samples: ENTITY_MSAA,
  });
  const eyesPipe = pipeline({
    layout: texturedPipelineLayout,
    module: entityModule,
    vs: "vs_eyes",
    fs: "fs_texture",
    blend: sourceOver,
    samples: ENTITY_MSAA,
  });
  const eyeGlowPipe = pipeline({
    layout: entityPipelineLayout,
    module: entityModule,
    vs: "vs_eye_glow",
    fs: "fs_eye_glow",
    blend: additive,
    samples: ENTITY_MSAA,
  });
  const entityParticlePipe = pipeline({
    layout: entityPipelineLayout,
    module: entityModule,
    vs: "vs_particle",
    fs: "fs_particle",
    blend: additive,
    samples: ENTITY_MSAA,
    buffers: [{
      arrayStride: 32,
      stepMode: "instance",
      attributes: [
        { shaderLocation: 0, offset: 0, format: "float32x4" },
        { shaderLocation: 1, offset: 16, format: "float32x4" },
      ],
    }],
  });

  const handPipe = pipeline({
    layout: dirPipelineLayout,
    module: dioramaModule,
    vs: "vs_hand",
    fs: "fs_hand",
    blend: additive,
    buffers: [
      {
        arrayStride: 12,
        stepMode: "instance",
        attributes: [{ shaderLocation: 0, offset: 0, format: "float32x3" }],
      },
      {
        arrayStride: 12,
        stepMode: "instance",
        attributes: [{ shaderLocation: 1, offset: 0, format: "float32x3" }],
      },
      {
        arrayStride: 12,
        stepMode: "instance",
        attributes: [{ shaderLocation: 2, offset: 0, format: "float32x3" }],
      },
    ],
  });
  const linePipe = pipeline({
    layout: dirPipelineLayout,
    module: dioramaModule,
    vs: "vs_line",
    fs: "fs_line",
    topology: "line-list",
    blend: additive,
    buffers: [{
      arrayStride: 16,
      stepMode: "vertex",
      attributes: [{ shaderLocation: 0, offset: 0, format: "float32x4" }],
    }],
  });
  const samplePipe = pipeline({
    layout: dirPipelineLayout,
    module: dioramaModule,
    vs: "vs_sample",
    fs: "fs_point",
    blend: additive,
    buffers: [{
      arrayStride: 96,
      stepMode: "instance",
      attributes: [
        { shaderLocation: 0, offset: 0, format: "float32x4" },
        { shaderLocation: 1, offset: 16, format: "float32x4" },
        { shaderLocation: 2, offset: 32, format: "float32x4" },
        { shaderLocation: 3, offset: 48, format: "float32x4" },
        { shaderLocation: 4, offset: 64, format: "float32x4" },
        { shaderLocation: 5, offset: 80, format: "float32x4" },
      ],
    }],
  });
  const ribbonPipe = pipeline({
    layout: dirPipelineLayout,
    module: dioramaModule,
    vs: "vs_ribbon",
    fs: "fs_point",
    blend: additive,
    buffers: [{
      arrayStride: 32,
      stepMode: "instance",
      attributes: [
        { shaderLocation: 0, offset: 0, format: "float32x4" },
        { shaderLocation: 1, offset: 16, format: "float32x4" },
      ],
    }],
  });
  const motePipe = pipeline({
    layout: dirPipelineLayout,
    module: dioramaModule,
    vs: "vs_mote",
    fs: "fs_point",
    blend: additive,
    buffers: [{
      arrayStride: 32,
      stepMode: "instance",
      attributes: [
        { shaderLocation: 0, offset: 0, format: "float32x4" },
        { shaderLocation: 1, offset: 16, format: "float32x4" },
      ],
    }],
  });

  // ---- Textures / baked entity layers --------------------------------------
  const sampler = device.createSampler({
    magFilter: "linear",
    minFilter: "linear",
    addressModeU: "clamp-to-edge",
    addressModeV: "clamp-to-edge",
  });

  const bodyCanvas = document.createElement("canvas");
  const eyesCanvas = document.createElement("canvas");

  let bodyTexture = null;
  let eyesTexture = null;
  let bodyBindGroup = null;
  let eyesBindGroup = null;
  let entityMsaa = null;

  function bakeEntities(w, h) {
    if (!w || !h) return;
    for (const canvas of [bodyCanvas, eyesCanvas]) {
      canvas.width = w;
      canvas.height = h;
    }

    const bodyCtx = bodyCanvas.getContext("2d");
    const eyesCtx = eyesCanvas.getContext("2d");
    bodyCtx.clearRect(0, 0, w, h);
    eyesCtx.clearRect(0, 0, w, h);
    config.bakeEntityBody(bodyCtx, w, h);
    config.bakeEntityEyes(eyesCtx, w, h);

    if (bodyTexture) bodyTexture.destroy();
    if (eyesTexture) eyesTexture.destroy();
    bodyTexture = device.createTexture({
      size: [w, h],
      format: "rgba8unorm",
      usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.RENDER_ATTACHMENT,
    });
    eyesTexture = device.createTexture({
      size: [w, h],
      format: "rgba8unorm",
      usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.RENDER_ATTACHMENT,
    });
    device.queue.copyExternalImageToTexture(
      { source: bodyCanvas },
      { texture: bodyTexture, premultipliedAlpha: true },
      [w, h]
    );
    device.queue.copyExternalImageToTexture(
      { source: eyesCanvas },
      { texture: eyesTexture, premultipliedAlpha: true },
      [w, h]
    );

    bodyBindGroup = device.createBindGroup({
      layout: textureLayout,
      entries: [
        { binding: 0, resource: sampler },
        { binding: 1, resource: bodyTexture.createView() },
      ],
    });
    eyesBindGroup = device.createBindGroup({
      layout: textureLayout,
      entries: [
        { binding: 0, resource: sampler },
        { binding: 1, resource: eyesTexture.createView() },
      ],
    });
  }

  function ensureMsaa(w, h) {
    if (entityMsaa) {
      entityMsaa.destroy();
      entityMsaa = null;
    }
    if (ENTITY_MSAA > 1) {
      entityMsaa = device.createTexture({
        size: [w, h],
        format,
        sampleCount: ENTITY_MSAA,
        usage: GPUTextureUsage.RENDER_ATTACHMENT,
      });
    }
  }

  // ---- Canvas setup (last, so a failure above can still fall back) ---------
  const entityContext = config.entityCanvas?.getContext("webgpu");
  const dioramaContext = config.dioramaCanvas.getContext("webgpu");
  if (!entityContext || !dioramaContext) {
    throw new Error("WebGPU canvas context unavailable");
  }

  let entityW = 0;
  let entityH = 0;
  let dirW = 0;
  let dirH = 0;

  function resizeIfNeeded() {
    const ew = config.entityCanvas.width;
    const eh = config.entityCanvas.height;
    if (ew !== entityW || eh !== entityH) {
      entityW = ew;
      entityH = eh;
      entityContext.configure({ device, format, alphaMode: "premultiplied" });
      if (ew && eh) {
        ensureMsaa(ew, eh);
        bakeEntities(ew, eh);
      }
    }
    const dw = config.dioramaCanvas.width;
    const dh = config.dioramaCanvas.height;
    if (dw !== dirW || dh !== dirH) {
      dirW = dw;
      dirH = dh;
      dioramaContext.configure({ device, format, alphaMode: "premultiplied" });
    }
  }

  resizeIfNeeded();

  const entityUniform = new Float32Array(20);
  const dirUniformData = new Float32Array(20);

  function render(state) {
    resizeIfNeeded();
    if (!dirW || !dirH) return;
    const canEntity = !!(entityW && entityH && bodyBindGroup && (ENTITY_MSAA === 1 || entityMsaa));

    if (canEntity) {
      const f = state.frame;
      entityUniform[0] = f.w;
      entityUniform[1] = f.h;
      entityUniform[2] = f.S;
      entityUniform[3] = state.time;
      entityUniform[4] = f.baseCx;
      entityUniform[5] = f.baseCy;
      entityUniform[6] = f.bodyDx;
      entityUniform[7] = f.bodyDy;
      entityUniform[8] = f.tendrilDx;
      entityUniform[9] = f.tendrilDy;
      entityUniform[10] = f.dpr;
      entityUniform[11] = 0;
      entityUniform[12] = f.faceDx;
      entityUniform[13] = f.faceDy;
      entityUniform[14] = f.glowX;
      entityUniform[15] = f.glowY;
      entityUniform[16] = 0;
      entityUniform[17] = f.chestPupilDx || 0;
      entityUniform[18] = f.chestPupilDy || 0;
      entityUniform[19] = 0;
      device.queue.writeBuffer(entityUniformVeil, 0, entityUniform);
      entityUniform[16] = 1;
      device.queue.writeBuffer(entityUniformBody, 0, entityUniform);
    }

    dirUniformData[0] = dirW;
    dirUniformData[1] = dirH;
    dirUniformData[2] = state.dpr;
    dirUniformData[3] = state.time;
    dirUniformData[4] = state.camYaw;
    dirUniformData[5] = state.camPitch;
    dirUniformData[6] = state.scroll;
    dirUniformData[7] = state.aspect;
    dirUniformData[8] = state.ptrX;
    dirUniformData[9] = state.ptrY;
    dirUniformData[10] = state.ptrActive;
    dirUniformData[11] = 0;
    dirUniformData[12] = state.center[0];
    dirUniformData[13] = state.center[1];
    dirUniformData[14] = state.center[2];
    dirUniformData[15] = 0;
    dirUniformData[16] = state.pentaRot[0];
    dirUniformData[17] = state.pentaRot[1];
    dirUniformData[18] = state.pentaRot[2];
    dirUniformData[19] = state.pentaRot[3];
    device.queue.writeBuffer(dirUniform, 0, dirUniformData);

    const encoder = device.createCommandEncoder();

    // ---- Cosmic entity -----------------------------------------------------
    if (canEntity) {
      const entityView = entityContext.getCurrentTexture().createView();
      const colorAttachment = ENTITY_MSAA > 1
        ? {
            view: entityMsaa.createView(),
            resolveTarget: entityView,
            clearValue: { r: 0, g: 0, b: 0, a: 0 },
            loadOp: "clear",
            storeOp: "store",
          }
        : {
            view: entityView,
            clearValue: { r: 0, g: 0, b: 0, a: 0 },
            loadOp: "clear",
            storeOp: "store",
          };
      const entityPass = encoder.beginRenderPass({
        colorAttachments: [colorAttachment],
      });
      entityPass.setBindGroup(0, entityBindGroupVeil);

      entityPass.setPipeline(tendrilPipe);
      entityPass.setVertexBuffer(0, tendrilVertexBuf);
      entityPass.setIndexBuffer(tendrilIndexBuf, "uint16");
      entityPass.drawIndexed(TENDRILL_STEPS * 6, 12);

      entityPass.setBindGroup(0, entityBindGroupBody);
      entityPass.drawIndexed(TENDRILL_STEPS * 6, 12);

      entityPass.setBindGroup(0, entityBindGroupVeil);
      entityPass.setPipeline(rimPipe);
      entityPass.setVertexBuffer(0, rimVertexBuf);
      entityPass.draw(TENDRILL_STEPS * 2, 12);

      entityPass.setPipeline(haloPipe);
      entityPass.draw(6);

      entityPass.setPipeline(bodyPipe);
      entityPass.setBindGroup(1, bodyBindGroup);
      entityPass.draw(6);

      entityPass.setPipeline(eyesPipe);
      entityPass.setBindGroup(1, eyesBindGroup);
      entityPass.draw(6);

      entityPass.setPipeline(eyeGlowPipe);
      entityPass.draw(6, 3);

      entityPass.setPipeline(entityParticlePipe);
      entityPass.setVertexBuffer(0, particleBuf);
      entityPass.draw(6, particleCount);
      entityPass.end();
    }

    // ---- Hand + pentachoron ------------------------------------------------
    const dirView = dioramaContext.getCurrentTexture().createView();
    const dirPass = encoder.beginRenderPass({
      colorAttachments: [{
        view: dirView,
        clearValue: { r: 0, g: 0, b: 0, a: 0 },
        loadOp: "clear",
        storeOp: "store",
      }],
    });
    dirPass.setBindGroup(0, dirBindGroup);

    if (handCount > 0) {
      dirPass.setPipeline(handPipe);
      dirPass.setVertexBuffer(0, handPosBuf);
      dirPass.setVertexBuffer(1, handNormBuf);
      dirPass.setVertexBuffer(2, handMetaBuf);
      dirPass.draw(6, handSurfCount);
      if (handCount > handSurfCount) {
        const offset = handSurfCount * 12;
        dirPass.setVertexBuffer(0, handPosBuf, offset);
        dirPass.setVertexBuffer(1, handNormBuf, offset);
        dirPass.setVertexBuffer(2, handMetaBuf, offset);
        dirPass.draw(6, handCount - handSurfCount);
      }
    }

    dirPass.setPipeline(linePipe);
    dirPass.setVertexBuffer(0, lineBuf);
    dirPass.draw(config.pentaEdges.length * 2);

    dirPass.setPipeline(samplePipe);
    dirPass.setVertexBuffer(0, sampleBuf);
    dirPass.draw(6, config.pentaSamples.length);

    dirPass.setPipeline(ribbonPipe);
    dirPass.setVertexBuffer(0, ribbonBuf);
    dirPass.draw(6, config.ribbons.length);

    dirPass.setPipeline(motePipe);
    dirPass.setVertexBuffer(0, moteBuf);
    dirPass.draw(6, config.motes.length);
    dirPass.end();

    device.queue.submit([encoder.finish()]);
  }

  return { render, uploadHand };
}
