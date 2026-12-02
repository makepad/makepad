/***********************************************************************
Copyright (c) 2006-2011, Skype Limited. All rights reserved.
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:
- Redistributions of source code must retain the above copyright notice,
this list of conditions and the following disclaimer.
- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.
- Neither the name of Internet Society, IETF or IETF Trust, nor the
names of specific contributors, may be used to endorse or promote
products derived from this software without specific prior written
permission.
THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE
LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR
CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
POSSIBILITY OF SUCH DAMAGE.
***********************************************************************/
// Ported to Rust from libopus 1.5.2 silk/tables_other.c.

pub(crate) const STEREO_PRED_QUANT_Q13: [i16; 16] = [
    -13732, -10050, -8266, -7526, -6500, -5000, -2950, -820, 820, 2950, 5000, 6500,
    7526, 8266, 10050, 13732,
];

pub(crate) const STEREO_PRED_JOINT_ICDF: [u8; 25] = [
    249, 247, 246, 245, 244, 234, 210, 202, 201, 200, 197, 174,
    82, 59, 56, 55, 54, 46, 22, 12, 11, 10, 9, 7,
    0,
];

pub(crate) const STEREO_ONLY_CODE_MID_ICDF: [u8; 2] = [
    64, 0,
];

pub(crate) const LBRR_FLAGS_2_ICDF: [u8; 3] = [
    203, 150, 0,
];

pub(crate) const LBRR_FLAGS_3_ICDF: [u8; 7] = [
    215, 195, 166, 125, 110, 82, 0,
];

pub(crate) const LSB_ICDF: [u8; 2] = [
    120, 0,
];

pub(crate) const LTPSCALE_ICDF: [u8; 3] = [
    128, 64, 0,
];

pub(crate) const TYPE_OFFSET_VAD_ICDF: [u8; 4] = [
    232, 158, 10, 0,
];

pub(crate) const TYPE_OFFSET_NO_VAD_ICDF: [u8; 2] = [
    230, 0,
];

pub(crate) const NLSF_INTERPOLATION_FACTOR_ICDF: [u8; 5] = [
    243, 221, 192, 181, 0,
];

pub(crate) const QUANTIZATION_OFFSETS_Q10: [[i16; 2]; 2] = [
    [100, 240],
    [32, 100],
];

pub(crate) const LTPSCALES_TABLE_Q14: [i16; 3] = [
    15565, 12288, 8192,
];

pub(crate) const UNIFORM3_ICDF: [u8; 3] = [
    171, 85, 0,
];

pub(crate) const UNIFORM4_ICDF: [u8; 4] = [
    192, 128, 64, 0,
];

pub(crate) const UNIFORM5_ICDF: [u8; 5] = [
    205, 154, 102, 51, 0,
];

pub(crate) const UNIFORM6_ICDF: [u8; 6] = [
    213, 171, 128, 85, 43, 0,
];

pub(crate) const UNIFORM8_ICDF: [u8; 8] = [
    224, 192, 160, 128, 96, 64, 32, 0,
];

pub(crate) const NLSF_EXT_ICDF: [u8; 7] = [
    100, 40, 16, 7, 3, 1, 0,
];

pub(crate) const LBRR_FLAGS_ICDF_PTR: [&[u8]; 2] = [&LBRR_FLAGS_2_ICDF, &LBRR_FLAGS_3_ICDF];
