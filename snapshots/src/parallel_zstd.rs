//! Reader that decompresses the independent frames of a multi-frame zstd archive in parallel.
use {
    crate::multiframe::ZSTD_FRAME_SIZE,
    agave_worker_pool::{WorkerPool, WorkerPoolConfig},
    crossbeam_channel::{Receiver, Sender, bounded, unbounded},
    std::{
        collections::VecDeque,
        io::{self, BufRead, Chain, Cursor, Read},
        mem,
        num::NonZeroUsize,
    },
    zstd::{
        stream::read::Decoder,
        zstd_safe::{
            self,
            zstd_sys::{ZSTD_ErrorCode, ZSTD_getErrorCode},
        },
    },
};

/// A mainnet archive reads at 6 GB/s with one decoder and tops out at 21 GB/s with 4, where copying
/// the decoded frames is the limit. Disk writes of the unpacked data usually limit the rate lower.
pub(crate) const NUM_DECODERS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
/// Bounds the memory of the frames in flight by decoding in parallel only frames up to 4 times the
/// archiver's frame size. Switches to serial decoding at the first larger frame.
const MAX_PARALLEL_FRAME_SIZE: u64 = 4 * ZSTD_FRAME_SIZE as u64;
/// One frame being decoded and one queued per decoder, to avoid waiting for the reader.
const FRAMES_IN_FLIGHT_PER_DECODER: usize = 2;

type CompressedFrame = Vec<u8>;
type DecodedFrame = Vec<u8>;

/// Where the compressed bytes come from
enum Input<R> {
    /// Cut into frames for the decoders, with the bytes read from the reader and not cut yet
    Parallel(R, Vec<u8>),
    /// Serves the rest of the archive from the first frame that is too large to decode in parallel
    Serial(Decoder<'static, Chain<Cursor<Vec<u8>>, R>>),
    /// Only while switching to the serial decoder
    Switching,
}

struct DecodeJob {
    compressed_frame: CompressedFrame,
    decoded_sender: Sender<io::Result<DecodedFrame>>,
}

/// Returns the decoded size of the frame starting in `frame_prefix`, or `u64::MAX` if unrecorded.
fn max_decoded_frame_size(frame_prefix: &[u8]) -> u64 {
    zstd_safe::get_frame_content_size(frame_prefix)
        .ok()
        .flatten()
        .unwrap_or(u64::MAX)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Returns the size of the frame at the start of `input`, or `Ok(None)` if `input` doesn't hold it
/// all yet. Fails if `input` isn't a valid frame.
fn find_frame_len(input: &[u8]) -> io::Result<Option<usize>> {
    fn is_src_size_wrong(code: zstd_safe::ErrorCode) -> bool {
        // Safety: the function only decodes the error code out of its argument.
        unsafe { ZSTD_getErrorCode(code) == ZSTD_ErrorCode::ZSTD_error_srcSize_wrong }
    }

    match zstd_safe::find_frame_compressed_size(input) {
        Ok(frame_len) => Ok(Some(frame_len)),
        Err(code) if is_src_size_wrong(code) => Ok(None),
        Err(code) => Err(invalid_data(zstd_safe::get_error_name(code))),
    }
}

/// Reads the frames from `input` and decodes them on a pool of workers. The calling thread only
/// copies the compressed and the decoded frames.
pub struct ParallelZstdReader<R> {
    input: Input<R>,
    max_parallel_frame_size: u64,
    read_any_input: bool,
    decoders: WorkerPool<DecodeJob>,
    buffers: BufferPool,
    /// Receivers of the results of the frames being decoded, in the input order
    pending_decoded_frames: VecDeque<Receiver<io::Result<DecodedFrame>>>,
    /// The decoded frame that `read` serves
    current_decoded_frame: Cursor<DecodedFrame>,
}

impl<R: BufRead> ParallelZstdReader<R> {
    /// Returns the reader of the frames in `input`. It decodes in parallel the frames that declare
    /// a decoded size up to `MAX_PARALLEL_FRAME_SIZE`, and the rest of the input serially.
    pub(crate) fn new(input: R, num_decoders: NonZeroUsize) -> io::Result<Self> {
        Self::with_max_frame_size(input, num_decoders, MAX_PARALLEL_FRAME_SIZE)
    }

    fn with_max_frame_size(
        input: R,
        num_decoders: NonZeroUsize,
        max_parallel_frame_size: u64,
    ) -> io::Result<Self> {
        let buffers = BufferPool::new();
        let decoder_buffers = buffers.clone();
        let decoders = WorkerPool::spawn(
            WorkerPoolConfig::new("solZstdDec", num_decoders),
            move |_worker_id| {
                let mut decoder = FrameDecoder {
                    decompressor: zstd::bulk::Decompressor::new()
                        .expect("the zstd decompression context should be created"),
                    buffers: decoder_buffers.clone(),
                };
                move |job: DecodeJob| decoder.decode(job)
            },
        )?;
        Ok(Self {
            input: Input::Parallel(input, Vec::new()),
            max_parallel_frame_size,
            read_any_input: false,
            decoders,
            buffers,
            pending_decoded_frames: VecDeque::new(),
            current_decoded_frame: Cursor::default(),
        })
    }

    /// Queues frames for decoding until the maximum number of them is in flight.
    fn queue_frames(&mut self) -> io::Result<()> {
        let max_frames_in_flight = self
            .decoders
            .num_workers()
            .saturating_mul(FRAMES_IN_FLIGHT_PER_DECODER);
        while self.pending_decoded_frames.len() < max_frames_in_flight
            && matches!(self.input, Input::Parallel(..))
        {
            let Some(compressed_frame) = self.cut_frame()? else {
                break;
            };
            let (decoded_sender, decoded_receiver) = bounded(1);
            self.decoders.send(DecodeJob {
                compressed_frame,
                decoded_sender,
            });
            self.pending_decoded_frames.push_back(decoded_receiver);
        }
        Ok(())
    }

    /// Cuts the next frame out of the input. Returns:
    /// - `Ok(Some(frame))` for a frame to decode in parallel
    /// - `Ok(None)` at the end of the input or after switching to the serial decoder
    fn cut_frame(&mut self) -> io::Result<Option<CompressedFrame>> {
        let Input::Parallel(reader, uncut_input) = &mut self.input else {
            return Ok(None);
        };
        let max_frame_len = zstd_safe::compress_bound(self.max_parallel_frame_size as usize);
        loop {
            if let Some(frame_len) = find_frame_len(uncut_input)? {
                if max_decoded_frame_size(&uncut_input[..frame_len]) > self.max_parallel_frame_size
                {
                    self.start_serial_decoder()?;
                    return Ok(None);
                }
                let mut next = self.buffers.get();
                next.extend_from_slice(&uncut_input[frame_len..]);
                uncut_input.truncate(frame_len);
                return Ok(Some(mem::replace(uncut_input, next)));
            }
            let room = max_frame_len.saturating_sub(uncut_input.len());
            if room == 0 {
                self.start_serial_decoder()?;
                return Ok(None);
            }
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                if uncut_input.is_empty() && self.read_any_input {
                    return Ok(None);
                }
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let chunk_len = chunk.len().min(room);
            uncut_input.extend_from_slice(&chunk[..chunk_len]);
            reader.consume(chunk_len);
            self.read_any_input = true;
        }
    }

    fn start_serial_decoder(&mut self) -> io::Result<()> {
        if let Input::Parallel(reader, uncut_input) =
            mem::replace(&mut self.input, Input::Switching)
        {
            let remaining_input = Cursor::new(uncut_input).chain(reader);
            self.input = Input::Serial(Decoder::with_buffer(remaining_input)?);
        }
        Ok(())
    }
}

impl<R: BufRead> Read for ParallelZstdReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let len = self.current_decoded_frame.read(buf)?;
            if len > 0 || buf.is_empty() {
                return Ok(len);
            }
            self.queue_frames()?;
            let Some(decoded_receiver) = self.pending_decoded_frames.pop_front() else {
                return match &mut self.input {
                    Input::Serial(serial_decoder) => serial_decoder.read(buf),
                    _ => Ok(0),
                };
            };
            let decoded_frame = decoded_receiver
                .recv()
                .map_err(|_| io::Error::other("zstd decoder thread exited"))??;
            let done = mem::replace(&mut self.current_decoded_frame, Cursor::new(decoded_frame));
            self.buffers.put(done.into_inner());
        }
    }
}

/// The state of a decoding worker.
struct FrameDecoder {
    decompressor: zstd::bulk::Decompressor<'static>,
    buffers: BufferPool,
}

impl FrameDecoder {
    fn decode(&mut self, job: DecodeJob) {
        let result = self.decode_frame(&job.compressed_frame);
        // The reader may be dropped before it takes the result.
        let _ = job.decoded_sender.send(result);
        self.buffers.put(job.compressed_frame);
    }

    fn decode_frame(&mut self, compressed_frame: &[u8]) -> io::Result<DecodedFrame> {
        let decoded_size = max_decoded_frame_size(compressed_frame);
        let mut output = self.buffers.get();
        output.reserve(decoded_size as usize);
        self.decompressor
            .decompress_to_buffer(compressed_frame, &mut output)?;
        Ok(output)
    }
}

/// Shared by the reader and the decoders for compressed and decoded frames, to avoid alloc churn.
#[derive(Clone)]
struct BufferPool {
    done_sender: Sender<Vec<u8>>,
    available_receiver: Receiver<Vec<u8>>,
}

impl BufferPool {
    fn new() -> Self {
        let (done_sender, available_receiver) = unbounded();
        Self {
            done_sender,
            available_receiver,
        }
    }

    fn get(&self) -> Vec<u8> {
        // Sized for a decoded frame of the archiver, which a compressed frame fits in too.
        self.available_receiver
            .try_recv()
            .unwrap_or_else(|_| Vec::with_capacity(ZSTD_FRAME_SIZE as usize))
    }

    fn put(&self, mut buffer: Vec<u8>) {
        buffer.clear();
        self.done_sender
            .send(buffer)
            .expect("the pool should keep its channel open");
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::multiframe::MultiFrameZstdWriter,
        rand::{Rng, rng},
        std::io::{BufReader, Write},
    };

    const TEST_FRAME_SIZE: u32 = 64 * 1024;
    const SMALL_INPUT_BUFFER_SIZE: usize = 1000;

    fn test_data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn compress(data: &[u8]) -> Vec<u8> {
        let mut writer = MultiFrameZstdWriter::new(Vec::new(), 1, TEST_FRAME_SIZE).unwrap();
        writer.write_all(data).unwrap();
        writer.finish().unwrap()
    }

    fn reader(archive: Vec<u8>, num_decoders: usize) -> impl Read {
        let input = BufReader::with_capacity(SMALL_INPUT_BUFFER_SIZE, Cursor::new(archive));
        let num_decoders = NonZeroUsize::new(num_decoders).unwrap();
        ParallelZstdReader::with_max_frame_size(input, num_decoders, TEST_FRAME_SIZE as u64)
            .unwrap()
    }

    fn decode(archive: Vec<u8>) -> io::Result<Vec<u8>> {
        let mut decoded = Vec::new();
        reader(archive, 3).read_to_end(&mut decoded)?;
        Ok(decoded)
    }

    /// Frames that the reader can't decode in parallel with `TEST_FRAME_SIZE` as the max frame size
    fn oversized_frames() -> [Vec<u8>; 3] {
        fn sized_frame(data: &[u8]) -> Vec<u8> {
            zstd::bulk::compress(data, 1).unwrap()
        }

        fn unsized_frame(data: &[u8]) -> Vec<u8> {
            let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
            encoder.write_all(data).unwrap();
            encoder.finish().unwrap()
        }

        let compressible = test_data(4 * TEST_FRAME_SIZE as usize);
        let mut incompressible = vec![0; 8 * TEST_FRAME_SIZE as usize];
        rng().fill(&mut incompressible[..]);
        [
            sized_frame(&compressible), // declared size over the max parallel frame size
            sized_frame(&incompressible), // compressed size over the max input buffered for a frame
            unsized_frame(&compressible), // no declared size
        ]
    }

    #[test]
    fn test_reads_frames_in_order() {
        let data = test_data(40 * TEST_FRAME_SIZE as usize + 12345);
        let archive = compress(&data);
        for num_decoders in [1, 3, 8] {
            let mut decoded = Vec::new();
            reader(archive.clone(), num_decoders)
                .read_to_end(&mut decoded)
                .unwrap();
            assert!(decoded == data, "{num_decoders} decoders");
        }
    }

    #[test]
    fn test_oversized_frame_switches_to_serial_decoding() {
        let tail = test_data(5 * TEST_FRAME_SIZE as usize);
        for oversized_frame in oversized_frames() {
            for num_frames_before in [0, 7] {
                let head = test_data(num_frames_before * TEST_FRAME_SIZE as usize);
                let oversized_data = zstd::decode_all(&oversized_frame[..]).unwrap();

                let archive = [compress(&head), oversized_frame.clone(), compress(&tail)].concat();
                let expected = [head, oversized_data, tail.clone()].concat();

                let decoded = decode(archive).unwrap();
                assert!(decoded == expected, "{num_frames_before} frames before");
            }
        }
    }

    #[test]
    fn test_truncated_archive_fails() {
        fn truncated(frames: &[&[u8]]) -> Vec<u8> {
            let archive = frames.concat();
            archive[..archive.len() - 10].to_vec()
        }

        let normal = compress(&test_data(2 * TEST_FRAME_SIZE as usize));
        let [declared_oversized, compressed_oversized, undeclared_size] = oversized_frames();
        let archives = [
            Vec::new(),
            truncated(&[&normal]),
            truncated(&[&normal, &declared_oversized]),
            truncated(&[&normal, &compressed_oversized]),
            truncated(&[&normal, &undeclared_size]),
        ];
        for archive in archives {
            let err = decode(archive).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn test_corrupt_frame_fails() {
        let mut archive = compress(&test_data(5 * TEST_FRAME_SIZE as usize));
        let first_frame_len = zstd_safe::find_frame_compressed_size(&archive).unwrap();
        archive[first_frame_len..first_frame_len + 4].fill(0);
        let err = decode(archive).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_drop_before_reading_everything() {
        let archive = compress(&test_data(100 * TEST_FRAME_SIZE as usize));
        reader(archive, 2).read_exact(&mut [0; 10]).unwrap();
    }
}
