//! Wire values for V3D 7.1, docs/hw-specs/rpi5-v3d-71-gpu.md §§4–5.
//! The texture, tile and memory encodings have independent number spaces.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OutputImageFormat {
    Srgb8Alpha8 = 0, Srgb = 1, Rgb10A2ui = 2, Rgb10A2 = 3,
    Abgr1555 = 4, AlphaMaskedAbgr1555 = 5, Abgr4444 = 6, Bgr565 = 7,
    R11fG11fB10f = 8,
    Rgba32f = 9, Rg32f = 10, R32f = 11,
    Rgba32i = 12, Rg32i = 13, R32i = 14,
    Rgba32ui = 15, Rg32ui = 16, R32ui = 17,
    Rgba16f = 18, Rg16f = 19, R16f = 20,
    Rgba16i = 21, Rg16i = 22, R16i = 23,
    Rgba16ui = 24, Rg16ui = 25, R16ui = 26,
    Rgba8 = 27, Rgb8 = 28, Rg8 = 29, R8 = 30,
    Rgba8i = 31, Rg8i = 32, R8i = 33,
    Rgba8ui = 34, Rg8ui = 35, R8ui = 36,
    Bstc8 = 39, D32f = 40, D24 = 41, D16 = 42, D24s8 = 43, S8 = 44,
    Rgba5551 = 45, Bstc8Srgb = 46, Bstc10 = 47, Bstc10Srgb = 48,
    Bstc10Pq = 49, Rgba10x6 = 50,
    Bstc10Hlg = 55, Rgba10x6Hlg = 56, Rgb10A2Hlg = 57,
    Bstc10PqBt1886 = 58, Rgba10x6PqBt1886 = 59, Rgb10A2PqBt1886 = 60,
    Bstc10HlgBt1886 = 61, Rgba10x6HlgBt1886 = 62, Rgb10A2HlgBt1886 = 63,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TextureDataFormat {
    R8 = 0, R8Snorm = 1, Rg8 = 2, Rg8Snorm = 3, Rgba8 = 4, Rgba8Snorm = 5,
    Rgb565 = 6, Rgba4 = 7, Rgb5A1 = 8, Rgb10A2 = 9,
    R16 = 10, R16Snorm = 11, Rg16 = 12, Rg16Snorm = 13,
    Rgba16 = 14, Rgba16Snorm = 15, R16f = 16, Rg16f = 17, Rgba16f = 18,
    R11fG11fB10f = 19, Rgb9E5 = 20, DepthComp16 = 21, DepthComp24 = 22,
    DepthComp32f = 23, Depth24X8 = 24, R4 = 25, R1 = 26, S8 = 27, S16 = 28,
    R32f = 29, Rg32f = 30, Rgba32f = 31,
    Rgb8Etc2 = 32, Rgb8PunchthroughA1 = 33, R11Eac = 34, SignedR11Eac = 35,
    Rg11Eac = 36, SignedRg11Eac = 37, Rgba8Etc2Eac = 38,
    YcbcrLuma = 39, Ycbcr420Chroma = 40,
    Bc1 = 48, Bc2 = 49, Bc3 = 50,
    Astc4x4 = 64, Astc5x4 = 65, Astc5x5 = 66, Astc6x5 = 67, Astc6x6 = 68,
    Astc8x5 = 69, Astc8x6 = 70, Astc8x8 = 71, Astc10x5 = 72, Astc10x6 = 73,
    Astc10x8 = 74, Astc10x10 = 75, Astc12x10 = 76, Astc12x12 = 77,
    R8i = 96, R8ui = 97, Rg8i = 98, Rg8ui = 99, Rgba8i = 100, Rgba8ui = 101,
    R16i = 102, R16ui = 103, Rg16i = 104, Rg16ui = 105, Rgba16i = 106, Rgba16ui = 107,
    R32i = 108, R32ui = 109, Rg32i = 110, Rg32ui = 111, Rgba32i = 112, Rgba32ui = 113,
    Rgb10A2ui = 114, A1Rgb5 = 115, Rgba10x6 = 116, Rg10x6 = 117, R10x6 = 118,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InternalType {
    Int8 = 0, Uint8 = 1, Unorm8 = 2,
    Int16 = 4, Uint16 = 5, Float16 = 6,
    Int32 = 8, Uint32 = 9, Float32 = 10,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RenderTargetTypeClamp {
    Int8 = 0, Int16 = 1, Int32 = 2,
    Uint8 = 4, Uint16 = 5, Uint32 = 6,
    Unorm8 = 8, Float16 = 9, Float32 = 10,
    Int8Clamped = 16, Int16Clamped = 17, Int32Clamped = 18,
    Uint8Clamped = 20, Uint16Clamped = 21, Uint32Clamped = 22,
    Float16ClampNorm = 24, Float16ClampPos = 25, Float16ClampPq = 26, Float16ClampHlg = 27,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InternalBpp {
    Bpp32 = 0, Bpp64 = 1, Bpp128 = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InternalDepthType {
    Depth32f = 0, Depth24 = 1, Depth16 = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BufferToStore {
    Rt0 = 0, Rt1 = 1, Rt2 = 2, Rt3 = 3, Rt4 = 4, Rt5 = 5, Rt6 = 6, Rt7 = 7,
    None = 8, Z = 9, Stencil = 10, ZStencil = 11,
}

impl BufferToStore {
    pub const COLOR: [Self; 8] = [
        Self::Rt0, Self::Rt1, Self::Rt2, Self::Rt3,
        Self::Rt4, Self::Rt5, Self::Rt6, Self::Rt7,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MemoryFormat {
    Raster = 0, LinearTile = 1, UbLinear1 = 2, UbLinear2 = 3, UifNoXor = 4, UifXor = 5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BlendFactor {
    Zero = 0, One = 1, SrcColor = 2, InvSrcColor = 3, DstColor = 4, InvDstColor = 5,
    SrcAlpha = 6, InvSrcAlpha = 7, DstAlpha = 8, InvDstAlpha = 9, ConstColor = 10,
    InvConstColor = 11, ConstAlpha = 12, InvConstAlpha = 13, SrcAlphaSaturate = 14,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BlendMode {
    Add = 0, Sub = 1, Rsub = 2, Min = 3, Max = 4, Mul = 5, Screen = 6, Darken = 7, Lighten = 8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CompareFunc {
    Never = 0, Less = 1, Equal = 2, LessEqual = 3, Greater = 4, NotEqual = 5, GreaterEqual = 6, Always = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StencilOp {
    Zero = 0, Keep = 1, Replace = 2, Incr = 3, Decr = 4, Invert = 5, IncWrap = 6, DecWrap = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PrimitiveMode {
    Points = 0, Lines = 1, LineLoop = 2, LineStrip = 3, Triangles = 4, TriangleStrip = 5, TriangleFan = 6,
    PointsTf = 16, LinesTf = 17, LineLoopTf = 18, LineStripTf = 19,
    TrianglesTf = 20, TriangleStripTf = 21, TriangleFanTf = 22,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IndexType {
    U8 = 0, U16 = 1, U32 = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WrapMode {
    Repeat = 0, Clamp = 1, Mirror = 2, Border = 3, MirrorOnce = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FilterMode {
    Linear = 0, Nearest = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BorderColorMode {
    TransparentBlack = 0, OpaqueBlack = 1, OpaqueWhite = 2, Follows = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Swizzle {
    Zero = 0, One = 1, Red = 2, Green = 3, Blue = 4, Alpha = 5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ZClipMode {
    None = 0, MinOneToOne = 1, ZeroToOne = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VaryingFlagsAction {
    Unchanged = 0, Zeroed = 1, Set = 2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TmuOp {
    AddPrefetch = 0, SubClear = 1, ExchangeFlush = 2, CompareExchangeFlush = 3,
    UminClearL1 = 4, Umax = 5, Smin = 6, Smax = 7, AndInc = 8, OrDec = 9, XorNot = 10,
    #[default]
    Regular = 15,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TransferFunc {
    None = 0, Srgb = 1, Pq = 2, Hlg = 3, PqBt1886 = 4, HlgBt1886 = 5,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum AttributeType {
    Half = 1,
    #[default]
    Float = 2,
    Fixed = 3, Byte = 4, Short = 5, Int = 6, PackedInt2101010 = 7,
}
