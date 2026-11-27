use std::collections::VecDeque;
use std::iter::{Cloned, Rev};

use fxprof_processed_profile::{
    FrameAddress, FrameFlags, FrameHandle, FrameSymbolInfo, ProcessHandle, Profile,
    SubcategoryHandle,
};

use super::interpreter::is_interpreted_frame_address;
use super::jit_category_manager::{JsFrame, JsName};
use super::lib_mappings::{AndroidArtInfo, JitSymbolInfo, LibMappingsHierarchy};
use super::types::{StackFrame, StackMode};
use super::unresolved_samples::ExtraLabelFrames;

#[derive(Debug)]
pub struct StackConverter {
    user_category: SubcategoryHandle,
    kernel_category: SubcategoryHandle,
    libart_frame_buffer: VecDeque<SecondPassFrameInfo>,
    jit_tier_frames: bool,
}

struct FirstPassFrameInfo {
    mode: StackMode,
    lookup_address: u64,
    from_ip: bool,
}

#[derive(Debug)]
struct SecondPassFrameInfo {
    location: FrameAddress,
    category: SubcategoryHandle,
    js_frame: Option<JsFrame>,
    art_info: Option<AndroidArtInfo>,
    symbol: Option<JitSymbolInfo>,
}

struct FirstPassIter<I: Iterator<Item = StackFrame>>(I);

struct SecondPassIter<'a, I: Iterator<Item = FirstPassFrameInfo>> {
    inner: I,
    process_handle: ProcessHandle,
    lib_mappings: &'a LibMappingsHierarchy,
    user_category: SubcategoryHandle,
    kernel_category: SubcategoryHandle,
}

struct LibartFilteringIter<'c, I: Iterator<Item = SecondPassFrameInfo>> {
    inner: I,
    last_emitted_was_java: bool,
    buffer: &'c mut VecDeque<SecondPassFrameInfo>,
}

struct ConvertedStackIterD<I: Iterator<Item = SecondPassFrameInfo>> {
    inner: I,
    pending_frame_handle: Option<FrameHandle>,
    pending_inner_label_frame: Option<FrameHandle>,
    js_name_for_baseline_interpreter: Option<JsName>,
    /// If true, JIT frames of JS functions get a separate JS frame on top, so that
    /// the JIT frame shows the tier (e.g. "Baseline: f") and the JS frame shows the
    /// function. If false, the JIT frame itself is the JS frame.
    jit_tier_frames: bool,
}

#[allow(clippy::type_complexity)]
pub struct ConvertedStackIter<'a>(
    ConvertedStackIterD<
        LibartFilteringIter<
            'a,
            SecondPassIter<'a, FirstPassIter<Rev<Cloned<std::slice::Iter<'a, StackFrame>>>>>,
        >,
    >,
);

impl<I: Iterator<Item = StackFrame>> Iterator for FirstPassIter<I> {
    type Item = FirstPassFrameInfo;

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let frame = self.0.next()?;
            let (mode, lookup_address, from_ip) = match frame {
                StackFrame::InstructionPointer(addr, mode) => (mode, addr, true),
                StackFrame::ReturnAddress(addr, mode) => (mode, addr.saturating_sub(1), false),
                StackFrame::AdjustedReturnAddress(addr, mode) => (mode, addr, false),
                StackFrame::TruncatedStackMarker => continue,
            };
            return Some(FirstPassFrameInfo {
                mode,
                lookup_address,
                from_ip,
            });
        }
    }
}

impl<I: Iterator<Item = FirstPassFrameInfo>> Iterator for SecondPassIter<'_, I> {
    type Item = SecondPassFrameInfo;

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }

    fn next(&mut self) -> Option<Self::Item> {
        let FirstPassFrameInfo {
            mode,
            lookup_address,
            from_ip,
        } = loop {
            let frame = self.inner.next()?;
            // Synthetic frames for interpreted code are only useful if a jitdump
            // record describes the code.
            if frame.mode == StackMode::User
                && is_interpreted_frame_address(frame.lookup_address)
                && self
                    .lib_mappings
                    .convert_address(frame.lookup_address)
                    .is_none()
            {
                continue;
            }
            break frame;
        };
        let (location, category, js_frame, art_info, symbol) = match mode {
            StackMode::User => match self.lib_mappings.convert_address(lookup_address) {
                Some((relative_lookup_address, info)) => {
                    let location = if from_ip {
                        let relative_address = relative_lookup_address;
                        FrameAddress::RelativeAddressFromInstructionPointer(
                            info.lib_handle,
                            relative_address,
                        )
                    } else {
                        FrameAddress::RelativeAddressFromAdjustedReturnAddress(
                            info.lib_handle,
                            relative_lookup_address,
                        )
                    };
                    (
                        location,
                        info.category.unwrap_or(self.user_category),
                        info.js_frame,
                        info.art_info,
                        info.symbol,
                    )
                }
                None => {
                    let p = self.process_handle;
                    let location = match from_ip {
                        true => FrameAddress::InstructionPointer(p, lookup_address),
                        false => FrameAddress::AdjustedReturnAddress(p, lookup_address),
                    };
                    (location, self.user_category, None, None, None)
                }
            },
            StackMode::Kernel => {
                let location = match from_ip {
                    true => FrameAddress::KernelInstructionPointer(lookup_address),
                    false => FrameAddress::KernelAdjustedReturnAddress(lookup_address),
                };
                (location, self.kernel_category, None, None, None)
            }
        };
        Some(SecondPassFrameInfo {
            location,
            category,
            js_frame,
            art_info,
            symbol,
        })
    }
}

impl<I: Iterator<Item = SecondPassFrameInfo>> Iterator for LibartFilteringIter<'_, I> {
    type Item = SecondPassFrameInfo;

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(buffered_libart_frame) = self.buffer.pop_front() {
            return Some(buffered_libart_frame);
        }

        let mut frame = self.inner.next()?;

        if self.last_emitted_was_java {
            // Buffer frames until we find a non-libart frame.
            while frame.art_info == Some(AndroidArtInfo::LibArt) {
                self.buffer.push_back(frame);

                match self.inner.next() {
                    Some(next_frame) => {
                        frame = next_frame;
                    }
                    None => {
                        return self.buffer.pop_front();
                    }
                }
            }
        }

        if frame.art_info == Some(AndroidArtInfo::JavaFrame) {
            self.buffer.clear();
            self.last_emitted_was_java = true;
            return Some(frame);
        }

        self.last_emitted_was_java = false;
        if self.buffer.is_empty() {
            Some(frame)
        } else {
            self.buffer.push_back(frame);
            self.buffer.pop_front()
        }
    }
}

impl<I: Iterator<Item = SecondPassFrameInfo>> ConvertedStackIterD<I> {
    /// Decides how to show a native frame of the JS function `js_name`.
    ///
    /// With `jit_tier_frames`, the native frame keeps its symbol name, which names
    /// the JIT tier. If the frame has a symbol, this returns `js_name` as the name
    /// of a separate JS frame on top of it. Frames without a symbol, such as
    /// jitdump frames, get both frames from symbolication, so this returns `None`.
    ///
    /// Otherwise, the native frame becomes the JS frame: this sets
    /// `native_frame_js_name` and returns `None`.
    fn extra_js_name_for(
        &self,
        js_name: JsName,
        has_symbol: bool,
        native_frame_js_name: &mut Option<JsName>,
    ) -> Option<JsName> {
        if self.jit_tier_frames {
            return has_symbol.then_some(js_name);
        }
        *native_frame_js_name = Some(js_name);
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        // Use the slice length as the size hint. This is a bit of a lie, unfortunately.
        // This iterator can yield more elements than self.inner if we add JS frames,
        // or fewer elements if the original iterator contains TruncatedStackMarker frames.
        // But it's a relatively good approximation.
        self.inner.size_hint()
    }

    fn next(&mut self, profile: &mut Profile) -> Option<FrameHandle> {
        if let Some(pending_frame_handle) = self.pending_frame_handle.take() {
            return Some(pending_frame_handle);
        }
        if let Some(label_frame) = self.pending_inner_label_frame.take() {
            return Some(label_frame);
        }
        let SecondPassFrameInfo {
            location,
            category,
            js_frame,
            symbol,
            ..
        } = self.inner.next()?;

        let mut frame_flags = FrameFlags::empty();
        let mut native_frame_js_name = None;
        let has_symbol = symbol.is_some();

        // Work around an imperfection in Spidermonkey's stack frames.
        // We sometimes have missing BaselineInterpreterStubs in the OSR-into-BaselineInterpreter case.
        // Usually, a BaselineInterpreter frame is directly preceded by a BaselineInterpreterStub frame.
        // However, sometimes you get InterpreterStub(x) -> None -> None -> None -> BaselineInterpreter,
        // without a BaselineInterpreterStub frame. In that case, the name "x" from the ancestor
        // InterpreterStub frame for the C++ interpreter should be used for the BaselineInterpreter
        // frame. This will create a stack node with the right name, category and JS-only flag,
        // and helps with correct attribution.
        // Unfortunately it means that we'll have two prepended JS label frames for the same function
        // in that case, but that's still better than accounting those samples to the wrong JS function.
        // Only the C++ interpreter OSRs into the Baseline Interpreter. Below a Baseline or Ion
        // frame, a stub-less BaselineInterpreter frame comes from a bailout and belongs to a
        // different function, so we leave it unnamed.
        let extra_js_name = match js_frame {
            Some(JsFrame::NativeFrameIsJs) => {
                frame_flags |= FrameFlags::IS_JS;
                None
            }
            Some(JsFrame::InterpreterStub(js_name)) => {
                // Remember the name for a potentially upcoming unnamed BaselineInterpreter frame.
                self.js_name_for_baseline_interpreter = Some(js_name);
                self.extra_js_name_for(js_name, has_symbol, &mut native_frame_js_name)
            }
            Some(JsFrame::RegularInAdditionToNativeFrame(js_name)) => {
                self.js_name_for_baseline_interpreter = None;
                self.extra_js_name_for(js_name, has_symbol, &mut native_frame_js_name)
            }
            Some(JsFrame::BaselineInterpreterStub(js_name)) => {
                // Discard the name of an ancestor JS function.
                self.js_name_for_baseline_interpreter = None;
                self.extra_js_name_for(js_name, has_symbol, &mut native_frame_js_name)
            }
            // The BaselineInterpreter frame doesn't name a function, so the JS
            // function always gets a separate frame.
            Some(JsFrame::BaselineInterpreter) => self.js_name_for_baseline_interpreter.take(),
            None => None,
        };

        // If the native frame is the JS frame, frames with a symbol get the JS
        // function name here. Frames without one, such as jitdump frames, get it
        // from symbolication, which strips the tier prefix from the symbol name.
        // We don't treat builtin functions as JS (e.g. filter/map/push), which
        // SpiderMonkey calls "self-hosted" functions.
        let native_frame_name = match native_frame_js_name {
            Some(JsName::NonBuiltin {
                name,
                source_location,
            }) => {
                frame_flags |= FrameFlags::IS_JS;
                Some((name, source_location))
            }
            _ => None,
        };

        // JIT code has no symbol file, so if we know the function's symbol we put it
        // on the frame directly. Other libraries get symbolicated later, from their
        // address.
        let mut frame_handle = match symbol {
            Some(symbol) => {
                let native_symbol = profile.handle_for_native_symbol(
                    symbol.lib_handle,
                    symbol.symbol_address,
                    symbol.symbol_size,
                    symbol.name,
                );
                // Without a JS function name, the frame uses the native symbol's name.
                let (name, source_location) = match native_frame_name {
                    Some((name, js_source_location))
                        if symbol.source_location.file_path.is_none() =>
                    {
                        (Some(name), js_source_location)
                    }
                    Some((name, _)) => (Some(name), symbol.source_location),
                    None => (None, symbol.source_location),
                };
                profile.handle_for_frame_with_address_and_symbol(
                    location,
                    FrameSymbolInfo {
                        name,
                        native_symbol,
                        source_location,
                    },
                    0,
                    category,
                    frame_flags,
                )
            }
            None => profile.handle_for_frame_with_address(location, category, frame_flags),
        };
        if let Some(JsName::NonBuiltin {
            name,
            source_location,
        }) = extra_js_name
        {
            // Prepend a JS frame.
            // We don't treat builtin functions as JS (e.g. filter/map/push), which
            // SpiderMonkey calls "self-hosted" functions.
            let prepended_js_frame = profile.handle_for_frame_with_label_and_source_location(
                name,
                source_location,
                category,
                FrameFlags::IS_JS,
            );
            let buffered_frame = std::mem::replace(&mut frame_handle, prepended_js_frame);
            self.pending_frame_handle = Some(buffered_frame);
        };

        Some(frame_handle)
    }
}

impl ConvertedStackIter<'_> {
    pub fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }

    pub fn next(&mut self, profile: &mut Profile) -> Option<FrameHandle> {
        self.0.next(profile)
    }
}

impl StackConverter {
    /// If `jit_tier_frames` is true, JIT frames of JS functions get a separate JS
    /// frame on top. See `ProfileCreationProps::jit_tier_frames`.
    pub fn new(
        user_category: SubcategoryHandle,
        kernel_category: SubcategoryHandle,
        jit_tier_frames: bool,
    ) -> Self {
        Self {
            user_category,
            kernel_category,
            libart_frame_buffer: VecDeque::new(),
            jit_tier_frames,
        }
    }

    /// Takes a stack going from callee to root caller.
    ///
    /// Returns an iterator going from root caller to callee.
    pub fn convert_stack<'a>(
        &'a mut self,
        process: ProcessHandle,
        stack: &'a [StackFrame],
        lib_mappings: &'a LibMappingsHierarchy,
        extra_label_frames: ExtraLabelFrames,
    ) -> ConvertedStackIter<'a> {
        let pass1 = FirstPassIter(stack.iter().cloned().rev());
        let pass2 = SecondPassIter {
            inner: pass1,
            process_handle: process,
            lib_mappings,
            user_category: self.user_category,
            kernel_category: self.kernel_category,
        };
        self.libart_frame_buffer.clear();
        let pass3 = LibartFilteringIter {
            inner: pass2,
            last_emitted_was_java: false,
            buffer: &mut self.libart_frame_buffer,
        };
        let pass4 = ConvertedStackIterD {
            inner: pass3,
            pending_frame_handle: extra_label_frames.outer,
            pending_inner_label_frame: extra_label_frames.inner,
            js_name_for_baseline_interpreter: None,
            jit_tier_frames: self.jit_tier_frames,
        };
        ConvertedStackIter(pass4)
    }
}
