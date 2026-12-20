const joints = new Uint16Array(1024), weights = new Float32Array(1024);
const palette = new Float32Array(64), positions = new Float32Array(256);
const output = new Float32Array(256);
for (let i = 0; i < joints.length; ++i) {
    joints[i] = (i * 13) & 63;
    weights[i] = (i & 3) < 2 ? 0.375 : 0.125;
}
for (let i = 0; i < 64; ++i) palette[i] = i * 0.25;
for (let i = 0; i < 256; ++i) positions[i] = i & 15;
function skin(n) {
    let sum = 0;
    for (let v = 0; v < n; ++v) {
        const dst = v & 255, start = dst * 4;
        let x = 0;
        for (let j = start; j < start + 4; ++j)
            x += weights[j] * (palette[joints[j]] + positions[dst]);
        output[dst] = x;
        sum += output[dst] * 32;
    }
    return sum;
}
