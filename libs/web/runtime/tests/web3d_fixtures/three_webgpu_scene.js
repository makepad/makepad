const N = 1000;
(async () => {
  const device = await (await navigator.gpu.requestAdapter()).requestDevice();
  device.addEventListener('uncapturederror', e => errs.push(e.error.message));
  device.pushErrorScope('validation');
  const ctx = document.getElementById('g').getContext('webgpu'), format = navigator.gpu.getPreferredCanvasFormat();
  ctx.configure({ device, format, alphaMode: 'premultiplied' });
  const usage = GPUBufferUsage, geo = cube(), inter = new Float32Array(geo.pos.length * 2);
  for (let i = 0; i < geo.pos.length / 3; i++) { inter.set(geo.pos.subarray(3 * i, 3 * i + 3), 6 * i); inter.set(geo.nrm.subarray(3 * i, 3 * i + 3), 6 * i + 3); }
  const make = (data, u) => { const b = device.createBuffer({ size: data.byteLength, usage: u | usage.COPY_DST }); device.queue.writeBuffer(b, 0, data); return b; };
  const vbuf = make(inter, usage.VERTEX), ibuf = make(geo.idx, usage.INDEX);
  const camera = device.createBuffer({ size: 80, usage: usage.UNIFORM | usage.COPY_DST });
  const object = make(new Float32Array([...M.rotY(0.5), 0.8, 0.3, 0.2, 1, 0.4, 0.6, 0, 0]), usage.UNIFORM);
  const seed = new Float32Array(8 * N).map((_, i) => i % 8 === 7 ? 0 : Math.sin(i * 7.31));
  const particles = make(seed, usage.STORAGE | usage.COPY_SRC);
  const sim = device.createBuffer({ size: 16, usage: usage.UNIFORM | usage.COPY_DST });
  const depth = device.createTexture({ size: [64, 64], format: 'depth24plus', usage: GPUTextureUsage.RENDER_ATTACHMENT });
  const pbrModule = device.createShaderModule({ code: WGSL_PBR });
  const pbr = device.createRenderPipeline({ layout: 'auto',
    vertex: { module: pbrModule, entryPoint: 'vs_main', buffers: [{ arrayStride: 24, attributes: [
      { shaderLocation: 0, offset: 0, format: 'float32x3' }, { shaderLocation: 1, offset: 12, format: 'float32x3' }] }] },
    fragment: { module: pbrModule, entryPoint: 'fs_main', targets: [{ format }] },
    primitive: { topology: 'triangle-list', cullMode: 'back' },
    depthStencil: { format: 'depth24plus', depthWriteEnabled: true, depthCompare: 'less' } });
  const update = device.createComputePipeline({ layout: 'auto', compute: { module: device.createShaderModule({ code: WGSL_COMPUTE }), entryPoint: 'main' } });
  const spriteModule = device.createShaderModule({ code: WGSL_SPRITES });
  const sprites = device.createRenderPipeline({ layout: 'auto',
    vertex: { module: spriteModule, entryPoint: 'vs' },
    fragment: { module: spriteModule, entryPoint: 'fs', targets: [{ format, blend: {
      color: { srcFactor: 'src-alpha', dstFactor: 'one', operation: 'add' }, alpha: { srcFactor: 'one', dstFactor: 'one', operation: 'add' } } }] },
    depthStencil: { format: 'depth24plus', depthWriteEnabled: false, depthCompare: 'less' } });
  const group = (pipe, i, entries) => device.createBindGroup({ layout: pipe.getBindGroupLayout(i),
    entries: entries.map((buffer, binding) => ({ binding, resource: { buffer } })) });
  const pbrCamera = group(pbr, 0, [camera]), pbrObject = group(pbr, 1, [object]);
  const updateGroup = group(update, 0, [particles, sim]), spriteGroup = group(sprites, 0, [camera, particles]);
  const scope = await device.popErrorScope();
  r.scope = scope === null ? 'none' : scope.message;
  function frame() {
    device.queue.writeBuffer(camera, 0, new Float32Array([...M.mul(M.persp(Math.PI / 3, 1, 0.1, 20), M.trans(0, 0, -3)), 0, 0, 3, 1]));
    device.queue.writeBuffer(sim, 0, new Float32Array([1 / 60, 9.8, 0, 0]));
    device.queue.writeBuffer(sim, 8, new Uint32Array([N]));
    const enc = device.createCommandEncoder();
    const cp = enc.beginComputePass(); cp.setPipeline(update); cp.setBindGroup(0, updateGroup); cp.dispatchWorkgroups(Math.ceil(N / 64)); cp.end();
    const rp = enc.beginRenderPass({
      colorAttachments: [{ view: ctx.getCurrentTexture().createView(), loadOp: 'clear', storeOp: 'store', clearValue: { r: 0.05, g: 0.05, b: 0.08, a: 1 } }],
      depthStencilAttachment: { view: depth.createView(), depthLoadOp: 'clear', depthStoreOp: 'store', depthClearValue: 1 } });
    rp.setPipeline(pbr); rp.setBindGroup(0, pbrCamera); rp.setBindGroup(1, pbrObject);
    rp.setVertexBuffer(0, vbuf); rp.setIndexBuffer(ibuf, 'uint16'); rp.drawIndexed(36);
    rp.setPipeline(sprites); rp.setBindGroup(0, spriteGroup); rp.draw(6, N);
    rp.end();
    device.queue.submit([enc.finish()]);
    frames++;
    if (frames < 3) requestAnimationFrame(frame); else readBack();
  }
  async function readBack() {
    const read = device.createBuffer({ size: seed.byteLength, usage: usage.MAP_READ | usage.COPY_DST });
    const enc = device.createCommandEncoder(); enc.copyBufferToBuffer(particles, 0, read, 0, seed.byteLength); device.queue.submit([enc.finish()]);
    await device.queue.onSubmittedWorkDone();
    await read.mapAsync(GPUMapMode.READ);
    r.mapped = new Float32Array(read.getMappedRange()).length; read.unmap();
  }
  requestAnimationFrame(frame);
})().catch(e => errs.push('threw: ' + e.message));
