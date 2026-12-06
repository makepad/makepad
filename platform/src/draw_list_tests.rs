    use super::*;
    use crate::texture::CxTexturePool;

    #[test]
    fn texture_slot_batching_comparison_is_symmetric() {
        let mut textures = CxTexturePool::default();
        let none: Option<Texture> = None;
        let texture_t = Some(textures.alloc(TextureFormat::Unknown));
        let texture_u = Some(textures.alloc(TextureFormat::Unknown));
        let merges =
            |existing: &Option<Texture>, new: &Option<Texture>| !texture_slots_neq(existing, new);

        assert!(merges(&none, &none));
        assert!(merges(&texture_t, &texture_t));
        assert!(!merges(&none, &texture_t));
        assert!(!merges(&texture_t, &none));
        assert!(!merges(&texture_t, &texture_u));
    }
