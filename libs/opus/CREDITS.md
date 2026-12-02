# Credits

This crate ports [libopus 1.5.2](https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz) to safe Rust.

- `src/range.rs` ports the byte range coder and Laplace distribution from
  `celt/entcode.c`, `celt/entdec.c`, `celt/entenc.c` and `celt/laplace.c`,
  with their headers and the constants and integer operations from
  `celt/mfrngcod.h` and `celt/ecintrin.h`. Its shared coder represents
  `ec_ctx` from `celt/entcode.h`. Its encoder snapshot supports the
  coarse-energy trial in `celt/quant_bands.c`.
- `src/packet.rs` ports the packet framing and sample counts from
  `src/opus.c` and `src/opus_decoder.c`.
- `src/decoder.rs` ports SILK, hybrid and CELT packet decoding, loss concealment,
  DTX, in-band FEC, redundant frames and mode transitions from `smooth_fade`,
  `opus_decode_frame` and `opus_decode_native` in `src/opus_decoder.c`.
  Its FEC and frame count tests adapt
  `test_decoder_code0` from `tests/test_opus_decode.c`.
- `tests/roundtrip.rs` uses the music generator and SNR measure from the
  audio encoder tests. `tests/no_alloc.rs` uses the platform test allocator for
  encode, decode, concealment and FEC.
- `src/lib.rs` defines the Rust crate interface and packet decoding errors.
  `src/celt/mod.rs` groups the CELT modules.
- `src/celt/tables.rs` holds the authored band, energy and signalling tables from
  `celt/modes.c`, `celt/quant_bands.c`, `celt/rate.c`, `celt/celt.c` and
  `celt/celt.h`, and the pre-emphasis coefficients from `celt/static_modes_float.h`.
- `src/celt/cwrs.rs` ports the PVQ recurrence, codeword indexing, pulse coding and
  fractional bit costs from `celt/cwrs.c`.
- `src/celt/mode.rs` constructs the standard 48 kHz mode, window and band logarithms
  from `celt/modes.c`, and the pulse cache from `celt/rate.c` and `celt/rate.h`.
- `src/celt/rate.rs` ports the allocation search and fine/PVQ bit split from
  `celt/rate.c`, pulse conversions from `celt/rate.h`, and cap lookup from `celt/celt.c`.
- `src/celt/energy.rs` ports coarse, fine and final energy coding and amplitude
  conversion from `celt/quant_bands.c` with the float logarithm from `celt/mathops.h`.
- `src/celt/fft.rs` ports the mixed-radix FFT, factorisation, bit reversal and
  twiddle generation from `celt/kiss_fft.c` and `celt/_kiss_fft_guts.h`.
- `src/celt/mdct.rs` ports the MDCT lookup, analysis, synthesis and overlap-add
  from `celt/mdct.c`.
- `src/celt/vq.rs` ports spreading rotations, PVQ search and resynthesis,
  collapse masks and stereo angles from `celt/vq.c`, with scalar arithmetic
  from `celt/mathops.h` and `celt/pitch.h`.
- `src/celt/bands.rs` ports band normalisation, folding, anti-collapse, spread
  selection and mono/stereo band quantisation from `celt/bands.c`, with the
  scalar helpers from `celt/mathops.h` and `celt/pitch.h`.
- `src/celt/lpc.rs` ports autocorrelation, Levinson-Durbin prediction and the FIR
  and IIR filters from `celt/celt_lpc.c`.
- `src/celt/pitch.rs` ports downsampling, cross-correlation, pitch search and period doubling removal
  from `celt/pitch.c` and `celt/pitch.h`.
- `src/celt/plc.rs` ports pitch and noise concealment from `celt/celt_decoder.c`.
- `src/celt/comb.rs` ports the scalar comb filter and its tap gains from `celt/celt.c`.
- `src/encoder.rs` ports the restricted-low-delay CBR path, DC rejection and
  stereo fade from `src/opus_encoder.c`, and single-frame starved-packet
  padding from `src/repacketizer.c`. The mid-stream restart ports the CELT
  reset, 2.5 ms prefill and prediction control from `src/opus_encoder.c`
  lines 2287–2294, with the filter and intra flags from `celt/celt_encoder.c`
  lines 2472–2479.
- `src/celt/encoder.rs` ports encoder state, pre-emphasis, pitch prefiltering with loss weakening,
  MDCT analysis, time/frequency signalling, spreading decisions and CBR frame coding from
  `celt/celt_encoder.c`.
- `src/celt/analysis.rs` ports the time-domain and band-energy transient
  decisions, dynamic allocation, time/frequency analysis, stereo analysis and allocation trim from
  `celt/celt_encoder.c`.
- `src/celt/decoder.rs` ports decoder state, reset, de-emphasis, synthesis,
  time/frequency signalling, overlap prefiltering and the good-frame decode path
  with a shared or independent range decoder from `celt/celt_decoder.c`.

- `src/silk/dec_api.rs` and `decode_frame.rs` port the decoder, packet and
  frame processing, channel initialization and rate changes from `silk/dec_API.c`,
  `silk/decode_frame.c`, `silk/init_decoder.c` and `silk/decoder_set_fs.c`.
- `src/silk/decode_core.rs` ports excitation, LTP and LPC synthesis from
  `silk/decode_core.c` and the scalar filter from `silk/LPC_analysis_filter.c`.
- `src/silk/stereo.rs` ports predictor decoding and stereo reconstruction from
  `silk/stereo_decode_pred.c` and `silk/stereo_MS_to_LR.c`.
- `src/silk/resampler.rs` ports the decoder's 48 kHz path from `silk/resampler.c`,
  `silk/resampler_private_IIR_FIR.c` and `silk/resampler_private_up2_HQ.c`.
- `src/silk/plc.rs` and `cng.rs` port concealment and comfort noise from `silk/PLC.c`,
  `silk/PLC.h`, `silk/sum_sqr_shift.c` and `silk/CNG.c`.
- `src/silk/mod.rs` holds decoder constants and shared types from
  `silk/define.h` and `silk/structs.h`. In test builds its decoder records the
  end of the packet header in `src/silk/dec_api.rs` for the LBRR check.
  `src/silk/macros.rs` ports the scalar
  fixed-point operations from `silk/SigProc_FIX.h`, `silk/macros.h` and `silk/Inlines.h`.
- The SILK decoder tables in `src/silk/` correspond to `silk/tables_other.c`,
  `silk/tables_pulses_per_block.c`, `silk/tables_pitch_lag.c`, `silk/tables_LTP.c`,
  `silk/tables_gain.c`, `silk/tables_NLSF_CB_NB_MB.c`, `silk/tables_NLSF_CB_WB.c`,
  `silk/table_LSF_cos.c`, `silk/pitch_est_tables.c` and `silk/resampler_rom.c`
  with the upsampling coefficients from `silk/resampler_rom.h`.
- `src/silk/decode_indices.rs`, `decode_pulses.rs`, `shell_coder.rs` and
  `code_signs.rs` port side-information, pulse, shell and sign decoding
  from the corresponding SILK C files.
- `src/silk/decode_parameters.rs`, `decode_pitch.rs`, `gain_quant.rs` and
  `log2lin.rs` port decoder parameter reconstruction, pitch lags, gain
  dequantization and log-to-linear conversion from their SILK C counterparts.
- `src/silk/nlsf_decode.rs`, `nlsf_unpack.rs`, `nlsf_stabilize.rs` and
  `nlsf2a.rs` port `silk/NLSF_decode.c`, `silk/NLSF_unpack.c`,
  `silk/NLSF_stabilize.c` and `silk/NLSF2A.c`.
- `src/silk/lpc_fit.rs`, `lpc_inv_pred_gain.rs`, `bwexpander.rs`,
  `bwexpander_32.rs` and `sort.rs` port coefficient fitting, scalar inverse
  prediction gain, bandwidth expansion and the int16 insertion sort from
  the corresponding SILK C files.

```text
Copyright 2001-2023 Xiph.Org, Skype Limited, Octasic,
                    Jean-Marc Valin, Timothy B. Terriberry,
                    CSIRO, Gregory Maxwell, Mark Borgerding,
                    Erik de Castro Lopo, Mozilla, Amazon
```

[COPYING](COPYING) contains the licence and links to the royalty-free patent
licences from Xiph.Org Foundation, Microsoft Corporation and Broadcom Corporation.
