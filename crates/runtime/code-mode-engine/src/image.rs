use nanocode_compression::{
    deflate::{Deflate, DeflateConfig, DeflateFlush, DeflateStatus, Strategy},
    inflate::{InflateStatus, inflate_all},
};

const LENGTH_BYTES: usize = size_of::<u64>();
const RAW_WINDOW_BITS: i32 = -15;
const LEVEL_BEST: i32 = 9;
const MEM_LEVEL_MAX: i32 = 9;

pub(crate) fn pack(image: &[u8]) -> Result<Vec<u8>, String> {
    let mut deflate = Deflate::new(DeflateConfig {
        level: LEVEL_BEST,
        window_bits: RAW_WINDOW_BITS,
        mem_level: MEM_LEVEL_MAX,
        strategy: Strategy::Default,
    })
    .map_err(|error| error.as_str().to_owned())?;
    let mut packed = (image.len() as u64).to_le_bytes().to_vec();
    let mut chunk = vec![0; image.len()];
    loop {
        let fed = usize::try_from(deflate.total_in()).map_err(|error| error.to_string())?;
        let before = deflate.total_out();
        let status = deflate
            .deflate(&image[fed..], &mut chunk, DeflateFlush::Finish)
            .map_err(|error| error.as_str().to_owned())?;
        let produced =
            usize::try_from(deflate.total_out() - before).map_err(|error| error.to_string())?;
        packed.extend_from_slice(&chunk[..produced]);
        if status == DeflateStatus::StreamEnd {
            return Ok(packed);
        }
        if produced == 0 && deflate.total_in() == fed as u64 {
            return Err("the Code Mode image does not deflate".to_owned());
        }
    }
}

pub(crate) fn unpack(packed: &[u8]) -> Result<Vec<u8>, String> {
    let Some((length, compressed)) = packed.split_first_chunk::<LENGTH_BYTES>() else {
        return Err("the packed Code Mode image has no length".to_owned());
    };
    let length = u64::from_le_bytes(*length);
    let length = usize::try_from(length)
        .map_err(|error| format!("a {length}-byte Code Mode image: {error}"))?;
    match inflate_all(RAW_WINDOW_BITS, compressed, length) {
        Ok((InflateStatus::StreamEnd, image)) if image.len() == length => Ok(image),
        Ok((_, image)) => Err(format!(
            "the packed Code Mode image inflates to {} of its {length} bytes",
            image.len()
        )),
        Err(error) => Err(error.as_str().to_owned()),
    }
}
