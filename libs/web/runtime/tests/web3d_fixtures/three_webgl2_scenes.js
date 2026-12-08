const W = 96, H = 64, N = 1000, P = 300;
const gl = document.getElementById('c').getContext('webgl2', { antialias: false });
function chk(tag) { const e = gl.getError(); if (e) errs.push(tag + ':' + e); }
const u = (p, name) => gl.getUniformLocation(p, name);
r.halfFloat = !!gl.getExtension('EXT_color_buffer_float');
const shadowProg = program(gl, THREE_VS + 'uniform mat4 modelMatrix; uniform mat4 shadowViewProj; attribute vec3 position;\nvoid main() { gl_Position = shadowViewProj * modelMatrix * vec4( position, 1.0 ); }', THREE_FS + 'void main() {}');
const pbr = program(gl, THREE_VS + PBR_VS, THREE_FS + PBR_FS);
const inst = program(gl, THREE_VS + `uniform mat4 viewMatrix; uniform mat4 projectionMatrix;
attribute vec3 position; attribute mat4 instanceMatrix; attribute vec3 instanceColor; varying vec3 vColor;
void main() { vColor = instanceColor; gl_Position = projectionMatrix * viewMatrix * instanceMatrix * vec4( position, 1.0 ); }`,
  THREE_FS + 'varying vec3 vColor;\nvoid main() { gl_FragColor = vec4( vColor, 1.0 ); gNormal = vec4( 0.5, 0.5, 1.0, 1.0 ); }');
const points = program(gl, THREE_VS + `uniform mat4 modelViewMatrix; uniform mat4 projectionMatrix; uniform float size; uniform float scale;
attribute vec3 position; attribute vec3 color; varying vec3 vColor;
void main() { vColor = color; vec4 mvPosition = modelViewMatrix * vec4( position, 1.0 ); gl_PointSize = size * ( scale / - mvPosition.z ); gl_Position = projectionMatrix * mvPosition; }`,
  THREE_FS + `uniform sampler2D map; varying vec3 vColor;
void main() { vec4 t = texture2D( map, gl_PointCoord ); if ( t.a < 0.01 ) discard; gl_FragColor = vec4( vColor * t.rgb, t.a ); gNormal = vec4( 0.0 ); }`);
const tone = program(gl, `#version 300 es
out vec2 vUv; void main() { vec2 p = vec2( float( ( gl_VertexID << 1 ) & 2 ), float( gl_VertexID & 2 ) ); vUv = p; gl_Position = vec4( p * 2.0 - 1.0, 0.0, 1.0 ); }`, `#version 300 es
precision highp float;
#define saturate( a ) clamp( a, 0.0, 1.0 )
in vec2 vUv; uniform sampler2D tColor; uniform sampler2D tNormal; uniform float toneMappingExposure; out vec4 outColor;
vec3 RRTAndODTFit( vec3 v ) { vec3 a = v * ( v + 0.0245786 ) - 0.000090537; vec3 b = v * ( 0.983729 * v + 0.4329510 ) + 0.238081; return a / b; }
vec3 ACESFilmicToneMapping( vec3 color ) {
  const mat3 ACESInputMat = mat3( vec3( 0.59719, 0.07600, 0.02840 ), vec3( 0.35458, 0.90834, 0.13383 ), vec3( 0.04823, 0.01566, 0.83777 ) );
  const mat3 ACESOutputMat = mat3( vec3( 1.60475, - 0.10208, - 0.00327 ), vec3( - 0.53108, 1.10813, - 0.07276 ), vec3( - 0.07367, - 0.00605, 1.07602 ) );
  color *= toneMappingExposure / 0.6; color = ACESInputMat * color; color = RRTAndODTFit( color ); color = ACESOutputMat * color;
  return saturate( color );
}
vec4 LinearTosRGB( in vec4 value ) {
  return vec4( mix( pow( value.rgb, vec3( 0.41666 ) ) * 1.055 - vec3( 0.055 ), value.rgb * 12.92, vec3( lessThanEqual( value.rgb, vec3( 0.0031308 ) ) ) ), value.a );
}
void main() { vec3 n = texture( tNormal, vUv ).xyz; outColor = LinearTosRGB( vec4( ACESFilmicToneMapping( texture( tColor, vUv ).rgb ) * ( 0.9 + 0.1 * n.z ), 1.0 ) ); }`);

function tex2d(fmt, w, h, filter) {
  const t = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, t); gl.texStorage2D(gl.TEXTURE_2D, 1, fmt, w, h);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, filter); gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, filter); return t;
}
// Scene B: a PCF shadow map in a depth-only target.
const shadowTex = tex2d(gl.DEPTH_COMPONENT24, 256, 256, gl.LINEAR);
gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_COMPARE_MODE, gl.COMPARE_REF_TO_TEXTURE); gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_COMPARE_FUNC, gl.LEQUAL);
const shadowFbo = gl.createFramebuffer(); gl.bindFramebuffer(gl.FRAMEBUFFER, shadowFbo);
gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.DEPTH_ATTACHMENT, gl.TEXTURE_2D, shadowTex, 0); gl.drawBuffers([gl.NONE]); gl.readBuffer(gl.NONE);
r.shadowComplete = gl.checkFramebufferStatus(gl.FRAMEBUFFER) === gl.FRAMEBUFFER_COMPLETE;
// Scene D: an MRT G-buffer (half float where the extension is there) with a depth-stencil renderbuffer.
const gColor = tex2d(r.halfFloat ? gl.RGBA16F : gl.RGBA8, W, H, gl.NEAREST), gNormalTex = tex2d(gl.RGBA8, W, H, gl.NEAREST);
const depthRb = gl.createRenderbuffer(); gl.bindRenderbuffer(gl.RENDERBUFFER, depthRb); gl.renderbufferStorage(gl.RENDERBUFFER, gl.DEPTH24_STENCIL8, W, H);
const gFbo = gl.createFramebuffer(); gl.bindFramebuffer(gl.FRAMEBUFFER, gFbo);
gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, gColor, 0);
gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT1, gl.TEXTURE_2D, gNormalTex, 0);
gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.DEPTH_STENCIL_ATTACHMENT, gl.RENDERBUFFER, depthRb);
gl.drawBuffers([gl.COLOR_ATTACHMENT0, gl.COLOR_ATTACHMENT1]);
r.gComplete = gl.checkFramebufferStatus(gl.FRAMEBUFFER) === gl.FRAMEBUFFER_COMPLETE;
gl.bindFramebuffer(gl.FRAMEBUFFER, null);
// Scene A maps: a flat normal map, a mipmapped environment cube, a soft point sprite.
const normalMap = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, normalMap);
gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 2, 2, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(16).fill(128).map((v, i) => i % 4 === 2 || i % 4 === 3 ? 255 : v));
const envMap = gl.createTexture(); gl.bindTexture(gl.TEXTURE_CUBE_MAP, envMap);
for (let f = 0; f < 6; f++) gl.texImage2D(gl.TEXTURE_CUBE_MAP_POSITIVE_X + f, 0, gl.RGBA, 4, 4, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(64).fill(40 + f * 30));
gl.generateMipmap(gl.TEXTURE_CUBE_MAP); gl.texParameteri(gl.TEXTURE_CUBE_MAP, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
const sprite = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, sprite);
gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 4, 4, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(64).map((_, i) => i % 4 === 3 ? (((i >> 2) % 4 === 0) ? 0 : 255) : 255));
// Geometry in vertex array objects, as Three.js binds it.
const ball = sphere(24, 16), uvs = [];
for (let i = 0; i < ball.pos.length; i += 3) uvs.push(Math.atan2(ball.pos[i + 2], ball.pos[i]) / (2 * Math.PI) + 0.5, Math.acos(ball.pos[i + 1]) / Math.PI);
const ballPos = buffer(gl, gl.ARRAY_BUFFER, ball.pos), ballIdx = buffer(gl, gl.ELEMENT_ARRAY_BUFFER, ball.idx);
function vao(prog, attrs, idx) {
  const v = gl.createVertexArray(); gl.bindVertexArray(v);
  for (const [name, buf, size] of attrs) attrib(gl, prog, name, buf, size);
  if (idx) gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, idx);
  gl.bindVertexArray(null); return v;
}
const shadowVao = vao(shadowProg, [['position', ballPos, 3]], ballIdx);
const pbrVao = vao(pbr, [['position', ballPos, 3], ['normal', ballPos, 3], ['uv', buffer(gl, gl.ARRAY_BUFFER, new Float32Array(uvs)), 2]], ballIdx);
// Scene C: an InstancedMesh of cubes (instanceMatrix + instanceColor) and a Points cloud.
const box = cube(), matrices = new Float32Array(16 * N), colors = new Float32Array(3 * N);
for (let i = 0; i < N; i++) { matrices.set(M.trans((i % 10) - 4.5, ((i / 10 | 0) % 10) - 4.5, -(i / 100 | 0) - 6), 16 * i); colors.set([i / N, 0.5, 1 - i / N], 3 * i); }
const instVao = gl.createVertexArray(); gl.bindVertexArray(instVao);
attrib(gl, inst, 'position', buffer(gl, gl.ARRAY_BUFFER, box.pos), 3);
const mLoc = gl.getAttribLocation(inst, 'instanceMatrix'); gl.bindBuffer(gl.ARRAY_BUFFER, buffer(gl, gl.ARRAY_BUFFER, matrices));
for (let c = 0; c < 4; c++) { gl.enableVertexAttribArray(mLoc + c); gl.vertexAttribPointer(mLoc + c, 4, gl.FLOAT, false, 64, c * 16); gl.vertexAttribDivisor(mLoc + c, 1); }
const cLoc = attrib(gl, inst, 'instanceColor', buffer(gl, gl.ARRAY_BUFFER, colors), 3); gl.vertexAttribDivisor(cLoc, 1);
gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, buffer(gl, gl.ELEMENT_ARRAY_BUFFER, box.idx)); gl.bindVertexArray(null);
const cloud = new Float32Array(3 * P).map((_, i) => Math.sin(i * 12.9898) * 2);
const pointsVao = vao(points, [['position', buffer(gl, gl.ARRAY_BUFFER, cloud), 3], ['color', buffer(gl, gl.ARRAY_BUFFER, cloud.map(Math.abs)), 3]]);
const fullscreen = gl.createVertexArray();
chk('setup');

const proj = M.persp(Math.PI / 4, W / H, 0.1, 50);
function frame() {
  const view = M.mul(M.trans(0, 0, -4), M.rotX(0.3)), model = M.rotY(frames * 0.1), modelView = M.mul(view, model);
  const lightViewProj = M.mul(M.persp(Math.PI / 3, 1, 1, 20), M.mul(M.trans(0, 0, -6), M.rotX(1.0)));
  const bias = [0.5,0,0,0, 0,0.5,0,0, 0,0,0.5,0, 0.5,0.5,0.5,1];
  // Pass 1: the shadow map, with polygon offset as Three.js's shadow bias.
  gl.bindFramebuffer(gl.FRAMEBUFFER, shadowFbo); gl.viewport(0, 0, 256, 256);
  gl.enable(gl.DEPTH_TEST); gl.depthFunc(gl.LEQUAL); gl.depthMask(true); gl.clear(gl.DEPTH_BUFFER_BIT);
  gl.enable(gl.POLYGON_OFFSET_FILL); gl.polygonOffset(1, 1);
  gl.useProgram(shadowProg); gl.bindVertexArray(shadowVao);
  gl.uniformMatrix4fv(u(shadowProg, 'modelMatrix'), false, model); gl.uniformMatrix4fv(u(shadowProg, 'shadowViewProj'), false, lightViewProj);
  gl.drawElements(gl.TRIANGLES, ball.idx.length, gl.UNSIGNED_SHORT, 0);
  gl.disable(gl.POLYGON_OFFSET_FILL);
  chk('shadow pass');
  // Pass 2: PBR sphere, instanced cubes and additive points into the G-buffer.
  gl.bindFramebuffer(gl.FRAMEBUFFER, gFbo); gl.viewport(0, 0, W, H);
  gl.clearBufferfv(gl.COLOR, 0, [0.02, 0.02, 0.03, 1]); gl.clearBufferfv(gl.COLOR, 1, [0.5, 0.5, 1, 1]); gl.clearBufferfi(gl.DEPTH_STENCIL, 0, 1, 0);
  gl.useProgram(pbr); gl.bindVertexArray(pbrVao);
  gl.uniformMatrix4fv(u(pbr, 'modelMatrix'), false, model); gl.uniformMatrix4fv(u(pbr, 'modelViewMatrix'), false, modelView);
  gl.uniformMatrix4fv(u(pbr, 'projectionMatrix'), false, proj); gl.uniformMatrix3fv(u(pbr, 'normalMatrix'), false, M.normal3(modelView));
  gl.uniformMatrix4fv(u(pbr, 'directionalShadowMatrix[0]'), false, M.mul(bias, lightViewProj));
  gl.uniform3f(u(pbr, 'directionalLights[0].direction'), 0.3, 0.8, 0.5); gl.uniform3f(u(pbr, 'directionalLights[0].color'), 2.5, 2.4, 2.2);
  gl.uniform3f(u(pbr, 'pointLights[0].position'), 1, 1, -3); gl.uniform3f(u(pbr, 'pointLights[0].color'), 4, 2, 1);
  gl.uniform1f(u(pbr, 'pointLights[0].distance'), 10); gl.uniform1f(u(pbr, 'pointLights[0].decay'), 2);
  gl.uniform3f(u(pbr, 'diffuse'), 0.8, 0.3, 0.2); gl.uniform1f(u(pbr, 'roughness'), 0.4); gl.uniform1f(u(pbr, 'metalness'), 0.6);
  gl.uniform1f(u(pbr, 'envMapIntensity'), 1); gl.uniform3f(u(pbr, 'ambientLightColor'), 0.1, 0.1, 0.12); gl.uniform2f(u(pbr, 'normalScale'), 1, 1);
  gl.uniform2f(u(pbr, 'shadowMapSize'), 256, 256); gl.uniform1f(u(pbr, 'shadowBias'), -0.0005);
  gl.activeTexture(gl.TEXTURE0); gl.bindTexture(gl.TEXTURE_2D, normalMap); gl.uniform1i(u(pbr, 'normalMap'), 0);
  gl.activeTexture(gl.TEXTURE1); gl.bindTexture(gl.TEXTURE_CUBE_MAP, envMap); gl.uniform1i(u(pbr, 'envMap'), 1);
  gl.activeTexture(gl.TEXTURE3); gl.bindTexture(gl.TEXTURE_2D, shadowTex); gl.uniform1i(u(pbr, 'directionalShadowMap[0]'), 3);
  gl.drawElements(gl.TRIANGLES, ball.idx.length, gl.UNSIGNED_SHORT, 0);
  chk('pbr');
  gl.useProgram(inst); gl.bindVertexArray(instVao);
  gl.uniformMatrix4fv(u(inst, 'viewMatrix'), false, view); gl.uniformMatrix4fv(u(inst, 'projectionMatrix'), false, proj);
  gl.drawElementsInstanced(gl.TRIANGLES, box.idx.length, gl.UNSIGNED_SHORT, 0, N);
  chk('instanced');
  gl.useProgram(points); gl.bindVertexArray(pointsVao);
  gl.uniformMatrix4fv(u(points, 'modelViewMatrix'), false, view); gl.uniformMatrix4fv(u(points, 'projectionMatrix'), false, proj);
  gl.uniform1f(u(points, 'size'), 4); gl.uniform1f(u(points, 'scale'), H / 2);
  gl.activeTexture(gl.TEXTURE0); gl.bindTexture(gl.TEXTURE_2D, sprite); gl.uniform1i(u(points, 'map'), 0);
  gl.enable(gl.BLEND); gl.blendFunc(gl.SRC_ALPHA, gl.ONE); gl.depthMask(false);
  gl.drawArrays(gl.POINTS, 0, P);
  gl.depthMask(true); gl.disable(gl.BLEND);
  chk('points');
  // Pass 3: tone mapping on a fullscreen triangle into the canvas.
  gl.bindFramebuffer(gl.FRAMEBUFFER, null); gl.viewport(0, 0, W, H); gl.disable(gl.DEPTH_TEST);
  gl.useProgram(tone); gl.bindVertexArray(fullscreen);
  gl.activeTexture(gl.TEXTURE0); gl.bindTexture(gl.TEXTURE_2D, gColor); gl.uniform1i(u(tone, 'tColor'), 0);
  gl.activeTexture(gl.TEXTURE1); gl.bindTexture(gl.TEXTURE_2D, gNormalTex); gl.uniform1i(u(tone, 'tNormal'), 1);
  gl.uniform1f(u(tone, 'toneMappingExposure'), 1);
  gl.drawArrays(gl.TRIANGLES, 0, 3);
  chk('tone mapping');
  frames++;
  if (frames < 3) requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
