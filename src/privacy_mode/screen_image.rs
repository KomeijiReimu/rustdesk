use base::message_proto::PrivacyScreenImage;

const MAX_CHUNK: usize = 64 * 1024;
const MAX_PAYLOAD: usize = 1 + 4 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Upload {
    id: Option<u64>,
    data: Vec<u8>,
}

impl Upload {
    pub(crate) fn receive(
        &mut self,
        chunk: &PrivacyScreenImage,
        permitted: bool,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        // Keep only the finished id so trailing chunks cannot cause extra replies.
        let same_id = self.id.replace(chunk.id) == Some(chunk.id);
        let mut data = std::mem::take(&mut self.data);
        if same_id && data.is_empty() {
            return Ok(None);
        }
        if !permitted {
            return Err("Privacy screen image not allowed");
        }
        if chunk.id == 0 || !chunk.error.is_empty() {
            return Err("Invalid privacy screen image request");
        }
        if !same_id {
            data.clear();
        }
        if chunk.offset as usize != data.len() {
            return Err("Invalid privacy screen image offset");
        }
        if chunk.reset {
            if chunk.last && chunk.offset == 0 && chunk.data.is_empty() {
                return Ok(Some(vec![255]));
            }
            return Err("Invalid privacy screen image reset");
        }
        if chunk.data.is_empty()
            || chunk.data.len() > MAX_CHUNK
            || data.len() + chunk.data.len() > MAX_PAYLOAD
            || (data.is_empty() && chunk.data[0] > 2)
        {
            return Err("Invalid privacy screen image chunk");
        }
        data.extend_from_slice(&chunk.data);
        if !chunk.last {
            self.data = data;
            return Ok(None);
        }
        // The renderer validates and decodes the JPEG before replacing any image.
        if !data[1..].starts_with(&[0xff, 0xd8, 0xff]) || !data.ends_with(&[0xff, 0xd9]) {
            return Err("Invalid privacy screen JPEG");
        }
        Ok(Some(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits_only_complete_images_and_explicit_resets() {
        let mut upload = Upload::default();
        let mut chunk = PrivacyScreenImage {
            id: 1,
            data: vec![2, 0xff, 0xd8].into(),
            ..Default::default()
        };
        assert_eq!(upload.receive(&chunk, true), Ok(None));
        chunk.offset = 3;
        chunk.data = vec![0xff, 0xe0, 0xff, 0xd9].into();
        chunk.last = true;
        assert_eq!(
            upload.receive(&chunk, true),
            Ok(Some(vec![2, 0xff, 0xd8, 0xff, 0xe0, 0xff, 0xd9]))
        );
        assert_eq!(upload.receive(&chunk, true), Ok(None));
        chunk.id = 2;
        chunk.reset = true;
        chunk.offset = 0;
        assert!(upload.receive(&chunk, true).is_err());
        chunk.id = 3;
        chunk.data = Default::default();
        assert_eq!(upload.receive(&chunk, true), Ok(Some(vec![255])));
    }

    #[test]
    fn rejects_wrong_id_order_and_revoked_permission_without_resuming() {
        for (id, offset, permitted) in [(2, 3, true), (1, 4, true), (1, 3, false)] {
            let mut upload = Upload::default();
            let mut chunk = PrivacyScreenImage {
                id: 1,
                data: vec![0, 0xff, 0xd8].into(),
                ..Default::default()
            };
            assert_eq!(upload.receive(&chunk, true), Ok(None));
            chunk.id = id;
            chunk.offset = offset;
            chunk.data = vec![0xff, 0xe0, 0xff, 0xd9].into();
            chunk.last = true;
            assert!(upload.receive(&chunk, permitted).is_err());
            chunk.id = 1;
            chunk.offset = 3;
            assert!(!matches!(upload.receive(&chunk, true), Ok(Some(_))));
        }
    }

    #[test]
    fn bounds_each_chunk_and_the_whole_image() {
        let mut upload = Upload::default();
        let mut chunk = PrivacyScreenImage {
            id: 1,
            data: vec![0; MAX_CHUNK + 1].into(),
            ..Default::default()
        };
        assert!(upload.receive(&chunk, true).is_err());
        chunk.id = 2;
        chunk.data = vec![0; MAX_CHUNK].into();
        for _ in 0..64 {
            assert_eq!(upload.receive(&chunk, true), Ok(None));
            chunk.offset += MAX_CHUNK as u32;
        }
        chunk.data = vec![0, 0].into();
        assert!(upload.receive(&chunk, true).is_err());
    }
}
