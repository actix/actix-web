use std::{cell::RefCell, io, mem::MaybeUninit, thread::LocalKey};

use bytes::Bytes;

use super::{decoder::Decoded, Writer};

#[derive(Debug, Clone, Copy)]
pub(super) enum Operation {
    Process,
    Flush,
    Finish,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Status {
    NeedsInput,
    NeedsOutput,
    Finished,
}

#[derive(Debug)]
pub(super) struct Step {
    consumed: usize,
    produced: usize,
    status: Status,
}

/// # Safety
///
/// When [`step()`](Self::step) returns `Ok`, the first [`Step::produced`] bytes of `output` must be
/// initialized.
pub(super) unsafe trait Session: Sized + 'static {
    fn new() -> io::Result<Self>;

    fn reset(&mut self) -> io::Result<()>;

    fn idle() -> &'static LocalKey<IdleSessions<Self>>;

    fn step(
        &mut self,
        input: &[u8],
        output: &mut [MaybeUninit<u8>],
        operation: Operation,
    ) -> io::Result<Step>;

    fn is_buffered(&self, _len: usize) -> bool {
        false
    }
}

pub(super) struct IdleSessions<S>(RefCell<Vec<Box<S>>>);

impl<S> IdleSessions<S> {
    const MAX_LEN: usize = 4;

    const fn new() -> Self {
        Self(RefCell::new(Vec::new()))
    }

    fn pop(&self) -> Option<Box<S>> {
        self.0.borrow_mut().pop()
    }

    fn is_full(&self) -> bool {
        self.0.borrow().len() >= Self::MAX_LEN
    }

    fn push(&self, session: Box<S>) {
        self.0.borrow_mut().push(session);
    }
}

pub(super) struct SessionWriter<S> {
    session: Option<Box<S>>,
    writer: Writer,
}

impl<S: Session> SessionWriter<S> {
    pub(super) fn new() -> Self {
        Self {
            session: None,
            writer: Writer::new(),
        }
    }

    pub(super) fn start(&mut self) -> io::Result<()> {
        if self.session.is_none() {
            let idle = S::idle().try_with(IdleSessions::pop).ok().flatten();

            self.session = Some(match idle {
                Some(session) => session,
                None => Box::new(S::new()?),
            });
        }

        Ok(())
    }

    pub(super) fn recycle(self) {
        if let Some(mut session) = self.session {
            let _ = S::idle().try_with(|idle| {
                if !idle.is_full() && session.reset().is_ok() {
                    idle.push(session);
                }
            });
        }
    }

    pub(super) fn get_mut(&mut self) -> &mut Writer {
        &mut self.writer
    }

    pub(super) fn is_buffered(&self, len: usize) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.is_buffered(len))
    }

    pub(super) fn write_all(&mut self, input: &[u8]) -> io::Result<()> {
        self.run(input, Operation::Process, usize::MAX).map(drop)
    }

    pub(super) fn decode(&mut self, mut input: Bytes) -> io::Result<Decoded> {
        const MAX_CHUNK_SIZE: usize = 256 * 1024;

        if input.is_empty() && self.session.is_none() {
            return Ok(Decoded {
                output: Bytes::new(),
                rest: None,
            });
        }

        let paused = self.run(&input, Operation::Process, MAX_CHUNK_SIZE)?;

        Ok(Decoded {
            output: self.writer.take(),
            rest: paused.map(|consumed| input.split_off(consumed)),
        })
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.run(&[], Operation::Flush, usize::MAX).map(drop)
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        self.run(&[], Operation::Finish, usize::MAX).map(drop)
    }

    fn run(
        &mut self,
        input: &[u8],
        operation: Operation,
        max_len: usize,
    ) -> io::Result<Option<usize>> {
        self.start()?;
        let Some(session) = &mut self.session else {
            unreachable!("stream should have started");
        };

        let expect_chunk = matches!(operation, Operation::Process);
        let mut consumed = 0;

        loop {
            let step = session.step(
                &input[consumed..],
                self.writer.spare_capacity_mut(expect_chunk, max_len),
                operation,
            )?;

            // SAFETY: `Session` guarantees that the first `produced` bytes of the spare capacity
            //         that was passed to `step()` are initialized.
            unsafe { self.writer.advance(step.produced)? };

            consumed += step.consumed;

            match step.status {
                Status::NeedsInput | Status::Finished if consumed == input.len() => {
                    return Ok(None)
                }
                Status::Finished => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected data after the end of the compressed stream",
                    ));
                }
                Status::NeedsInput | Status::NeedsOutput => {}
            }

            if self.writer.buf.len() == max_len {
                return Ok(Some(consumed));
            }
        }
    }

    pub(super) fn finish_decoding(&mut self) -> io::Result<()> {
        match self.session {
            Some(_) => self.finish(),
            None => Ok(()),
        }
    }
}

macro_rules! impl_idle {
    ($session:ty) => {
        fn idle() -> &'static LocalKey<IdleSessions<Self>> {
            thread_local! {
                static IDLE: IdleSessions<$session> = const { IdleSessions::new() };
            }

            &IDLE
        }
    };
}

#[cfg(feature = "compress-brotli")]
pub(super) mod brotli {
    use brotli_decompressor::{
        BrotliDecoderHasMoreOutput, BrotliDecoderTakeOutput, BrotliDecompressStream, BrotliResult,
        BrotliState, StandardAlloc,
    };
    use mbrotli::{
        Compressor, EncoderConfig, EncoderSessionOwned, EncoderStatus, Quality, RetentionPolicy,
    };

    use super::*;

    pub(in super::super) type Encoder = SessionWriter<EncoderSession>;
    pub(in super::super) type Decoder = SessionWriter<DecoderSession>;

    pub(in super::super) struct EncoderSession(EncoderSessionOwned);

    // SAFETY: On success, `process_uninit()` initializes the first `produced` bytes of its output.
    unsafe impl Session for EncoderSession {
        fn new() -> io::Result<Self> {
            const CONFIG: EncoderConfig = EncoderConfig::new().with_quality(Quality::Q3);

            const MAX_IDLE_BYTES: usize = 4 * 1024 * 1024;

            Compressor::builder(CONFIG)
                .with_retention(RetentionPolicy::Bounded {
                    max_bytes: MAX_IDLE_BYTES,
                })
                .build()
                .map_err(io::Error::other)?
                .into_session(Default::default())
                .map_err(io::Error::other)
                .map(Self)
        }

        impl_idle!(EncoderSession);

        fn reset(&mut self) -> io::Result<()> {
            self.0.reinit(Default::default()).map_err(io::Error::other)
        }

        fn step(
            &mut self,
            input: &[u8],
            output: &mut [MaybeUninit<u8>],
            operation: Operation,
        ) -> io::Result<Step> {
            let operation = match operation {
                Operation::Process => mbrotli::Operation::Process,
                Operation::Flush => mbrotli::Operation::Flush,
                Operation::Finish => mbrotli::Operation::Finish,
            };

            let progress = self
                .0
                .process_uninit(input, output, operation)
                .map_err(io::Error::other)?;

            Ok(Step {
                consumed: progress.consumed,
                produced: progress.produced,
                status: match progress.status {
                    EncoderStatus::NeedsInput => Status::NeedsInput,
                    EncoderStatus::NeedsOutput => Status::NeedsOutput,
                    EncoderStatus::Finished => Status::Finished,
                },
            })
        }
    }

    pub(in super::super) struct DecoderSession(
        BrotliState<StandardAlloc, StandardAlloc, StandardAlloc>,
    );

    // SAFETY: `produced` is the length of the initialized slice that is copied to the start of the
    //         output.
    unsafe impl Session for DecoderSession {
        fn new() -> io::Result<Self> {
            Ok(Self(BrotliState::new_strict(
                StandardAlloc::default(),
                StandardAlloc::default(),
                StandardAlloc::default(),
            )))
        }

        impl_idle!(DecoderSession);

        fn reset(&mut self) -> io::Result<()> {
            *self = Self::new()?;
            Ok(())
        }

        fn step(
            &mut self,
            input: &[u8],
            output: &mut [MaybeUninit<u8>],
            operation: Operation,
        ) -> io::Result<Step> {
            let mut consumed = 0;

            let result = BrotliDecompressStream(
                &mut input.len(),
                &mut consumed,
                input,
                &mut 0,
                &mut 0,
                &mut [],
                &mut 0,
                &mut self.0,
            );

            if let BrotliResult::ResultFailure = result {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid brotli stream",
                ));
            }

            let mut produced = output.len();
            let decoded = BrotliDecoderTakeOutput(&mut self.0, &mut produced);
            write_uninit(&mut output[..produced], &decoded[..produced]);

            let status = match result {
                _ if BrotliDecoderHasMoreOutput(&self.0) => Status::NeedsOutput,
                BrotliResult::NeedsMoreOutput => Status::NeedsOutput,
                BrotliResult::ResultSuccess => Status::Finished,
                _ => match operation {
                    Operation::Process | Operation::Flush => Status::NeedsInput,
                    Operation::Finish => return Err(io::ErrorKind::UnexpectedEof.into()),
                },
            };

            Ok(Step {
                consumed,
                produced,
                status,
            })
        }
    }

    fn write_uninit(dst: &mut [MaybeUninit<u8>], src: &[u8]) {
        // SAFETY: `MaybeUninit<u8>` has the same layout as `u8` and may hold any initialized byte.
        let src = unsafe { &*(src as *const [u8] as *const [MaybeUninit<u8>]) };
        dst.copy_from_slice(src);
    }
}

#[cfg(feature = "compress-zstd")]
pub(super) mod zstd {
    use zstd_safe::{
        get_error_name, zstd_sys::ZSTD_EndDirective, CCtx, CParameter, DCtx, InBuffer, OutBuffer,
        ResetDirective, WriteBuf,
    };

    use super::*;

    pub(in super::super) type Encoder = SessionWriter<EncoderSession>;
    pub(in super::super) type Decoder = SessionWriter<DecoderSession>;

    pub(in super::super) struct EncoderSession {
        ctx: CCtx<'static>,

        block_remaining: usize,
    }

    // SAFETY: `produced` is the position that `compress_stream2()` advanced the output buffer to,
    //         which is the number of bytes that it wrote to its start.
    unsafe impl Session for EncoderSession {
        fn new() -> io::Result<Self> {
            let mut ctx = CCtx::try_create().ok_or(io::ErrorKind::OutOfMemory)?;

            ctx.set_parameter(CParameter::CompressionLevel(3))
                .map_err(from_code)?;

            Ok(Self {
                ctx,
                block_remaining: CCtx::in_size(),
            })
        }

        impl_idle!(EncoderSession);

        fn reset(&mut self) -> io::Result<()> {
            self.block_remaining = CCtx::in_size();

            // Keeps all memory. Its size depends on the level only and is less than 4 MiB.
            self.ctx
                .reset(ResetDirective::SessionOnly)
                .map(drop)
                .map_err(from_code)
        }

        fn step(
            &mut self,
            input: &[u8],
            output: &mut [MaybeUninit<u8>],
            operation: Operation,
        ) -> io::Result<Step> {
            let input_len = input.len();
            let mut output = UninitBuf(output);
            let mut output = OutBuffer::around(&mut output);
            let mut input = InBuffer::around(input);

            let status = match operation {
                Operation::Process => {
                    self.block_remaining = self
                        .ctx
                        .compress_stream(&mut output, &mut input)
                        .map_err(from_code)?;

                    // Output that does not fit is kept for later.
                    if input.pos() == input_len {
                        Status::NeedsInput
                    } else {
                        Status::NeedsOutput
                    }
                }

                Operation::Flush | Operation::Finish => {
                    let (directive, complete) = match operation {
                        Operation::Finish => (ZSTD_EndDirective::ZSTD_e_end, Status::Finished),
                        _ => (ZSTD_EndDirective::ZSTD_e_flush, Status::NeedsInput),
                    };

                    let pending = self
                        .ctx
                        .compress_stream2(&mut output, &mut input, directive)
                        .map_err(from_code)?;

                    if pending == 0 {
                        complete
                    } else {
                        Status::NeedsOutput
                    }
                }
            };

            Ok(Step {
                consumed: input.pos(),
                produced: output.pos(),
                status,
            })
        }

        fn is_buffered(&self, len: usize) -> bool {
            len < self.block_remaining
        }
    }

    #[cfg(test)]
    impl EncoderSession {
        pub(in super::super) fn size(&self) -> usize {
            self.ctx.sizeof()
        }
    }

    fn from_code(code: usize) -> io::Error {
        io::Error::other(get_error_name(code))
    }

    struct UninitBuf<'a>(&'a mut [MaybeUninit<u8>]);

    // SAFETY: The pointer and capacity are those of a mutable slice, and `as_slice()` does not
    //         expose any uninitialized bytes.
    unsafe impl WriteBuf for UninitBuf<'_> {
        fn as_slice(&self) -> &[u8] {
            &[]
        }

        fn capacity(&self) -> usize {
            self.0.len()
        }

        fn as_mut_ptr(&mut self) -> *mut u8 {
            self.0.as_mut_ptr().cast()
        }

        unsafe fn filled_until(&mut self, _len: usize) {
            // The number of bytes written is obtained from the position of the `OutBuffer`.
        }
    }

    pub(in super::super) struct DecoderSession {
        ctx: DCtx<'static>,

        at_frame_end: bool,
    }

    // SAFETY: `produced` is the position that `decompress_stream()` advanced the output buffer to,
    //         which is the number of bytes that it wrote to its start.
    unsafe impl Session for DecoderSession {
        fn new() -> io::Result<Self> {
            Ok(Self {
                ctx: DCtx::try_create().ok_or(io::ErrorKind::OutOfMemory)?,
                at_frame_end: false,
            })
        }

        impl_idle!(DecoderSession);

        fn reset(&mut self) -> io::Result<()> {
            const MAX_IDLE_BYTES: usize = 4 * 1024 * 1024;

            if self.ctx.sizeof() > MAX_IDLE_BYTES {
                *self = Self::new()?;
                return Ok(());
            }

            self.at_frame_end = false;
            self.ctx
                .reset(ResetDirective::SessionOnly)
                .map(drop)
                .map_err(from_code)
        }

        fn step(
            &mut self,
            input: &[u8],
            output: &mut [MaybeUninit<u8>],
            operation: Operation,
        ) -> io::Result<Step> {
            let input_len = input.len();
            let output_len = output.len();
            let mut output = UninitBuf(output);
            let mut output = OutBuffer::around(&mut output);
            let mut input = InBuffer::around(input);

            // Without input after the end of a frame, a new frame would be started.
            if input_len > 0 || !self.at_frame_end {
                let hint = self
                    .ctx
                    .decompress_stream(&mut output, &mut input)
                    .map_err(from_code)?;

                self.at_frame_end = hint == 0;
            }

            let status = if input.pos() < input_len || output.pos() == output_len {
                Status::NeedsOutput
            } else {
                match operation {
                    Operation::Process | Operation::Flush => Status::NeedsInput,
                    Operation::Finish if self.at_frame_end => Status::Finished,
                    Operation::Finish => return Err(io::ErrorKind::UnexpectedEof.into()),
                }
            };

            Ok(Step {
                consumed: input.pos(),
                produced: output.pos(),
                status,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recycle_many<S: Session>() -> usize {
        let mut writers = (0..10)
            .map(|_| SessionWriter::<S>::new())
            .collect::<Vec<_>>();

        for writer in &mut writers {
            writer.start().unwrap();
        }

        for writer in writers {
            writer.recycle();
        }

        S::idle().with(|idle| idle.0.borrow().len())
    }

    #[test]
    fn number_of_idle_sessions_is_bounded() {
        #[cfg(feature = "compress-brotli")]
        {
            assert_eq!(recycle_many::<brotli::EncoderSession>(), 4);
            assert_eq!(recycle_many::<brotli::DecoderSession>(), 4);
        }

        #[cfg(feature = "compress-zstd")]
        {
            assert_eq!(recycle_many::<zstd::EncoderSession>(), 4);
            assert_eq!(recycle_many::<zstd::DecoderSession>(), 4);
        }
    }

    #[cfg(feature = "compress-zstd")]
    #[test]
    fn idle_zstd_encoders_use_less_than_4_mib() {
        let mut encoder = zstd::Encoder::new();
        encoder.write_all(&vec![b'a'; 10 * 1024 * 1024]).unwrap();
        encoder.finish().unwrap();

        assert!(encoder.session.unwrap().size() < 4 * 1024 * 1024);
    }
}
