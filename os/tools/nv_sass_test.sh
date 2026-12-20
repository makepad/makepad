#!/usr/bin/env bash
# Gate script of the pure-Rust SASS compiler (os/platforms/x86_64/nv_sass).
#
#   nv_sass_test.sh static   source audits: no `unsafe` in src/, no crate from outside the repo
#   nv_sass_test.sh cpu      the library and CPU pipeline tests (any host)
#   nv_sass_test.sh live     the live sm_120 tests (a Linux host with an sm_120 GPU and libcuda)
#   nv_sass_test.sh all      all three, then the verdict line (default)
#
# Each live test runs in its own process: a GPU fault poisons the CUDA context of the
# process that caused it, and must not hide the other tests' results.
set -u
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-D warnings"
cd "$(dirname "$0")/../platforms/x86_64/nv_sass" || exit 2
what=${1:-all}
status=0
unsafe_src=-1
outside_deps=-1
kernels=0
s3c=0
s3e=0
disasm=fail
bench=fail
depgraph=fail
neg_ctrl=fail

static_gate() {
    unsafe_src=$(grep -rnw --include='*.rs' unsafe src | grep -v 'forbid(unsafe_code)' | wc -l | tr -d ' ')
    grep -q '^#!\[forbid(unsafe_code)\]' src/lib.rs || unsafe_src=$((unsafe_src + 1))
    # every package of the build graph (normal, build and dev) must be a path in this repository
    local tree
    tree=$(cargo tree --offline --prefix none -e normal,build,dev 2>/dev/null) || { echo "static: cargo tree failed"; status=1; return; }
    outside_deps=$(printf '%s\n' "$tree" | grep -v '(/' | grep -c . | tr -d ' ')
    # code (not comments) never names the driver, its linker or the toolkit
    if grep -rnE 'cuLink|ptxas|nvcc|libcuda|dlopen' src | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' | grep -q .; then
        echo "static: src/ mentions the driver, the linker or the toolkit"
        status=1
    fi
    echo "static: unsafe_src=$unsafe_src outside_deps=$outside_deps"
    [ "$unsafe_src" = 0 ] && [ "$outside_deps" = 0 ] || status=1
}

cpu_gate() {
    if ! cargo test --release --offline --lib --test unit_pipeline 2>&1; then
        echo "cpu: FAILED"
        status=1
        return
    fi
    if ! (cd ../nv && cargo test --release --offline); then
        echo "cpu: driver regression FAILED"
        status=1
        return
    fi
    echo "cpu: ok"
}

live_gate() {
    local kernel_tests="canary_store_constant vec_add_vs_ptx fma_axpy_and_elementwise_scale_vs_ptx
        branch_loop_and_add_row_bias_vs_ptx silu_transcendental_vs_ptx row_sum_shared_bar_shfl_vs_ptx
        llm_rms_norm_vs_ptx multi_width_mem_vec4_vs_ptx"
    if ! cargo test --release --offline --test blackwell_live --no-run 2>&1; then
        echo "live: build FAILED"
        status=1
        return
    fi
    local new_kernels="norm_v4 softmax_mask_v4 swiglu_v4 rope_multi gemv_q80 bf16_matvec gemm_shared_f16 tensor_core_hmma_f16_gemm tensor_core_hmma_bf16_gemm"
    local t
    for t in $kernel_tests; do
        live_one "$t" || { status=1; return; }
        kernels=$((kernels+1))
    done
    live_one negative_control_proves_raw_sass_execution || { status=1; return; }
    for t in $new_kernels; do
        live_one "s3c_${t}_vs_ptx" || { status=1; return; }
        s3c=$((s3c+1))
    done
    for t in s3e_async_copy s3e_atomics s3e_warpsync s3e_pred_ldg s3e_divrem s3e_gemv_q4k s3e_gemv_q6k s3e_attention_d64 s3e_gated_delta_net_v4 s3e_attn_decode; do
        live_one "$t" || { status=1; return; }
        s3e=$((s3e+1))
    done
    depgraph=ok
    live_one s3c_nvdisasm_agreement_and_negative_control || { status=1; return; }
    neg_ctrl=ok
    disasm=ok
    live_one s3c_bench_sass_vs_ptxas || { status=1; return; }
    bench=ok
}

live_one() {
    local log
    if ! log=$(NV_SASS_REQUIRE_DEVICE=1 cargo test --release --offline --test blackwell_live -- --exact "blackwell_live_$1" --nocapture 2>&1); then
        printf '%s\n' "$log"; echo "live: $1 FAILED"; return 1
    fi
    printf '%s\n' "$log"
    [[ "$log" == *"test result: ok. 1 passed"* ]] || { echo "live: $1 missing"; return 1; }
    echo "live: $1 ok"
}

case "$what" in
    static) static_gate ;;
    cpu) cpu_gate ;;
    live) live_gate ;;
    all)
        static_gate
        if [ "$status" = 0 ]; then cpu_gate; fi
        if [ "$status" = 0 ]; then live_gate; fi
        if [ "$status" = 0 ] && [ "$kernels" = 8 ] && [ "$s3c" = 9 ] && [ "$s3e" = 10 ] && [ "$disasm" = ok ] && [ "$bench" = ok ]; then
            echo "MAKEPADOS_SLICE3E_PASS: arch=sm_120 s3a=$kernels/8 s3c=$s3c/9 s3e=$s3e/10 hmma_f16=ok hmma_bf16=ok dp4a_q80=ok nvdisasm=$disasm depgraph=$depgraph neg_ctrl=$neg_ctrl bench=$bench unsafe_src=$unsafe_src outside_deps=$outside_deps"
        else
            echo "MAKEPADOS_SLICE3E_FAIL: arch=sm_120 s3a=$kernels/8 s3c=$s3c/9 s3e=$s3e/10 nvdisasm=$disasm depgraph=$depgraph neg_ctrl=$neg_ctrl bench=$bench unsafe_src=$unsafe_src outside_deps=$outside_deps"
            status=1
        fi
        ;;
    *) echo "usage: $0 [static|cpu|live|all]"; exit 2 ;;
esac
exit $status
