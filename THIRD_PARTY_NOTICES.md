# Third-party notices

Makepad's own code is licensed `MIT OR Apache-2.0`. This file records third-party work that code in
this repository follows, and carries the notices its licences ask for. No file of these projects is
vendored here. Any distribution, source or binary, that includes the listed code must include this
file.

Some crates carry a notices file of their own, next to their `Cargo.toml` (for example under
`libs/ai/models/`).

## Mesa 3D: MIT

Used in: `os/platforms/apple/drivers/apple_agx/` (Apple GPU descriptors and shader encodings).

- From Mesa (<https://gitlab.freedesktop.org/mesa/mesa>), in `src/asahi/`: `compiler/agx_pack.c`,
  `genxml/cmdbuf.xml`, `isa/AGX2.xml`, `layout/formats.c`, `layout/layout.c`, `lib/agx_ppp.h`,
  `lib/agx_usc.h`, `lib/decode.c`, `libagx/libagx_dgc.h`, `vulkan/hk_queue.c`.
- From the Gravity Linux fork of Mesa (<https://github.com/GravityLinux/mesa>), in `src/gravity/`:
  the `agx_apple9*` files of `compiler/` and `lib/`.

Each of these files is marked MIT.

> Copyright 2021-2025 Alyssa Rosenzweig  
> Copyright 2023-2025 Valve Corporation  
> Copyright 2017-2019 Alyssa Rosenzweig  
> Copyright 2017-2019 Connor Abbott  
> Copyright 2019 Collabora, Ltd.  
> Copyright 2022-2023 Collabora Ltd. and Red Hat Inc.  
> Copyright © 2016 Red Hat.  
> Copyright © 2016 Bas Nieuwenhuizen  
> Copyright © 2015 Intel Corporation  
> Copyright 2026 The Asahi Linux Contributors  
>
> Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
> associated documentation files (the "Software"), to deal in the Software without restriction,
> including without limitation the rights to use, copy, modify, merge, publish, distribute,
> sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all copies or
> substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
> NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
> NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
> DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT
> OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## Intel iwlwifi: BSD-3-Clause

Used in: `os/drivers/net/wireless/src/iwlwifi/` (register map, firmware image format, command and
descriptor layouts, boot order).

From `drivers/net/wireless/intel/iwlwifi/` of the Linux kernel: `iwl-csr.h`, `iwl-prph.h`,
`iwl-fh.h`, `iwl-trans.h`, `iwl-context-info.h`, `iwl-context-info-gen3.h` (now
`iwl-context-info-v2.h`), `iwl-nvm-parse.c`, `fw/file.h`, `fw/api/{alive,cmdhdr,commands,rs,rx,tx}.h`,
`cfg/{22000,ax210}.c`, and `ctxt-info.c`, `drv.c`, `internal.h`, `trans-gen2.c` and `tx-gen2.c` of
`pcie/`.

Intel offers each of these files under `GPL-2.0 OR BSD-3-Clause`. Makepad uses them under
**BSD-3-Clause** only. Files of that driver marked GPL-2.0 alone (for example `mvm/rs.h`) are not
used and must not be. Intel's firmware images have their own licence and are never part of this
repository.

> Copyright (C) 2003-2015, 2018-2026 Intel Corporation  
> Copyright (C) 2013-2015 Intel Mobile Communications GmbH  
> Copyright (C) 2015-2017 Intel Deutschland GmbH  
>
> Redistribution and use in source and binary forms, with or without modification, are permitted
> provided that the following conditions are met:
>
> 1. Redistributions of source code must retain the above copyright notice, this list of conditions
>    and the following disclaimer.
> 2. Redistributions in binary form must reproduce the above copyright notice, this list of
>    conditions and the following disclaimer in the documentation and/or other materials provided
>    with the distribution.
> 3. Neither the name of the copyright holder nor the names of its contributors may be used to
>    endorse or promote products derived from this software without specific prior written
>    permission.
>
> THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR
> IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
> FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR
> CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
> DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
> DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER
> IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT
> OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
