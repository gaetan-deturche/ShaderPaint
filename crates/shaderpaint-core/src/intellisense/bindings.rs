//! Hand-written COM bindings for DXC's `dxcisense.h` (v1.9.2602), which the `windows` crate's metadata lacks.
//! Vtables are complete up to the last method the port calls, in header order; interface parameters going in are
//! raw pointers (`as_raw()`), interfaces coming out are `*mut Option<T>`.
#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals, dead_code, clippy::too_many_arguments)]

use std::ffi::c_void;

use windows::core::{BOOL, BSTR, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCSTR, PSTR};

macro_rules! com_interface {
    ($name:ident, $vtbl:ident, $iid:literal, { $( $(#[$doc:meta])* fn $method:ident($($arg:ident: $ty:ty),* $(,)?); )* }) => {
        #[repr(transparent)]
        #[derive(Clone, PartialEq, Eq, Debug)]
        pub struct $name(IUnknown);

        unsafe impl Interface for $name {
            type Vtable = $vtbl;
            const IID: GUID = GUID::from_u128($iid);
        }

        #[repr(C)]
        pub struct $vtbl {
            pub base__: IUnknown_Vtbl,
            $( pub $method: unsafe extern "system" fn(this: *mut c_void, $($ty),*) -> HRESULT, )*
        }

        impl $name {
            $(
                $(#[$doc])*
                pub unsafe fn $method(&self, $($arg: $ty),*) -> HRESULT {
                    unsafe { (Interface::vtable(self).$method)(Interface::as_raw(self), $($arg),*) }
                }
            )*
        }
    };
}

pub const CLSID_DxcIntelliSense: GUID = GUID::from_u128(0x3047833c_d1c0_4b8e_9d40_102878605985);

// DxcDiagnosticSeverity
pub type DxcDiagnosticSeverity = u32;
pub const DxcDiagnostic_Ignored: DxcDiagnosticSeverity = 0;
pub const DxcDiagnostic_Note: DxcDiagnosticSeverity = 1;
pub const DxcDiagnostic_Warning: DxcDiagnosticSeverity = 2;
pub const DxcDiagnostic_Error: DxcDiagnosticSeverity = 3;
pub const DxcDiagnostic_Fatal: DxcDiagnosticSeverity = 4;

// DxcDiagnosticDisplayOptions
pub type DxcDiagnosticDisplayOptions = u32;
pub const DxcDiagnostic_DisplaySourceLocation: DxcDiagnosticDisplayOptions = 0x01;
pub const DxcDiagnostic_DisplayColumn: DxcDiagnosticDisplayOptions = 0x02;

// DxcTranslationUnitFlags
pub type DxcTranslationUnitFlags = u32;
pub const DxcTranslationUnitFlags_DetailedPreprocessingRecord: DxcTranslationUnitFlags = 0x01;
pub const DxcTranslationUnitFlags_UseCallerThread: DxcTranslationUnitFlags = 0x800;

// DxcCursorFormatting
pub type DxcCursorFormatting = u32;
pub const DxcCursorFormatting_UseLanguageOptions: DxcCursorFormatting = 0x1;

// DxcCursorKind (the kinds the port tests)
pub type DxcCursorKind = u32;
pub const DxcCursor_UnexposedDecl: DxcCursorKind = 1;
pub const DxcCursor_StructDecl: DxcCursorKind = 2;
pub const DxcCursor_UnionDecl: DxcCursorKind = 3;
pub const DxcCursor_ClassDecl: DxcCursorKind = 4;
pub const DxcCursor_EnumDecl: DxcCursorKind = 5;
pub const DxcCursor_FunctionDecl: DxcCursorKind = 8;
pub const DxcCursor_ParmDecl: DxcCursorKind = 10;
pub const DxcCursor_CXXMethod: DxcCursorKind = 21;
pub const DxcCursor_Namespace: DxcCursorKind = 22;
pub const DxcCursor_Constructor: DxcCursorKind = 24;
pub const DxcCursor_ConversionFunction: DxcCursorKind = 26;
pub const DxcCursor_FunctionTemplate: DxcCursorKind = 30;
pub const DxcCursor_ClassTemplate: DxcCursorKind = 31;
pub const DxcCursor_ClassTemplatePartialSpecialization: DxcCursorKind = 32;

// DxcCursorKindFlags
pub type DxcCursorKindFlags = u32;

// DxcCodeCompleteFlags
pub type DxcCodeCompleteFlags = u32;
pub const DxcCodeCompleteFlags_None: DxcCodeCompleteFlags = 0;

// DxcCompletionChunkKind
pub type DxcCompletionChunkKind = u32;
pub const DxcCompletionChunk_TypedText: DxcCompletionChunkKind = 1;

pub type DxcGlobalOptions = u32;
pub type DxcTypeKind = u32;

com_interface!(IDxcCursor, IDxcCursor_Vtbl, 0x1467b985_288d_4d2a_80c1_ef89c42c40bc, {
    fn GetExtent(range: *mut Option<IDxcSourceRange>);
    fn GetLocation(result: *mut Option<IDxcSourceLocation>);
    fn GetKind(result: *mut DxcCursorKind);
    fn GetKindFlags(result: *mut DxcCursorKindFlags);
    fn GetSemanticParent(result: *mut Option<IDxcCursor>);
    fn GetLexicalParent(result: *mut Option<IDxcCursor>);
    fn GetCursorType(result: *mut Option<IDxcType>);
    fn GetNumArguments(result: *mut i32);
    fn GetArgumentAt(index: i32, result: *mut Option<IDxcCursor>);
    fn GetReferencedCursor(result: *mut Option<IDxcCursor>);
    fn GetDefinitionCursor(result: *mut Option<IDxcCursor>);
    fn FindReferencesInFile(
        file: *mut c_void,
        skip: u32,
        top: u32,
        result_length: *mut u32,
        result: *mut *mut Option<IDxcCursor>,
    );
    fn GetSpelling(result: *mut PSTR);
    fn IsEqualTo(other: *mut c_void, result: *mut BOOL);
    fn IsNull(result: *mut BOOL);
    fn IsDefinition(result: *mut BOOL);
    fn GetDisplayName(result: *mut BSTR);
    fn GetQualifiedName(include_template_args: BOOL, result: *mut BSTR);
    fn GetFormattedName(formatting: DxcCursorFormatting, result: *mut BSTR);
    fn GetChildren(skip: u32, top: u32, result_length: *mut u32, result: *mut *mut Option<IDxcCursor>);
    fn GetSnappedChild(location: *mut c_void, result: *mut Option<IDxcCursor>);
});

com_interface!(IDxcDiagnostic, IDxcDiagnostic_Vtbl, 0x4f76b234_3659_4d33_99b0_3b0db994b564, {
    fn FormatDiagnostic(options: DxcDiagnosticDisplayOptions, result: *mut PSTR);
    fn GetSeverity(result: *mut DxcDiagnosticSeverity);
    fn GetLocation(result: *mut Option<IDxcSourceLocation>);
    fn GetSpelling(result: *mut PSTR);
    fn GetCategoryText(result: *mut PSTR);
    fn GetNumRanges(result: *mut u32);
    /// IDxcDiagnostic::GetRangeAt: NEVER call it (access violation whenever ranges exist); slot kept for the
    /// vtable order only.
    fn ReservedGetRangeAtNeverCall(index: u32, result: *mut Option<IDxcSourceRange>);
    fn GetNumFixIts(result: *mut u32);
    fn GetFixItAt(index: u32, replacement_range: *mut Option<IDxcSourceRange>, text: *mut PSTR);
});

com_interface!(IDxcFile, IDxcFile_Vtbl, 0xbb2fca9e_1478_47ba_b08c_2c502ada4895, {
    fn GetName(result: *mut PSTR);
    fn IsEqualTo(other: *mut c_void, result: *mut BOOL);
});

com_interface!(IDxcIntelliSense, IDxcIntelliSense_Vtbl, 0xb1f99513_46d6_4112_8169_dd0d6053f17d, {
    fn CreateIndex(index: *mut Option<IDxcIndex>);
    fn GetNullLocation(location: *mut Option<IDxcSourceLocation>);
    fn GetNullRange(location: *mut Option<IDxcSourceRange>);
    fn GetRange(start: *mut c_void, end: *mut c_void, location: *mut Option<IDxcSourceRange>);
    fn GetDefaultDiagnosticDisplayOptions(value: *mut DxcDiagnosticDisplayOptions);
    fn GetDefaultEditingTUOptions(value: *mut DxcTranslationUnitFlags);
    fn CreateUnsavedFile(file_name: PCSTR, contents: PCSTR, content_length: u32, result: *mut Option<IDxcUnsavedFile>);
});

com_interface!(IDxcIndex, IDxcIndex_Vtbl, 0x937824a0_7f5a_4815_9ba7_7fc0424f4173, {
    fn SetGlobalOptions(options: DxcGlobalOptions);
    fn GetGlobalOptions(options: *mut DxcGlobalOptions);
    fn ParseTranslationUnit(
        source_filename: PCSTR,
        command_line_args: *const PCSTR,
        num_command_line_args: i32,
        unsaved_files: *const *mut c_void,
        num_unsaved_files: u32,
        options: DxcTranslationUnitFlags,
        translation_unit: *mut Option<IDxcTranslationUnit>,
    );
});

com_interface!(IDxcSourceLocation, IDxcSourceLocation_Vtbl, 0x8e7ddf1c_d7d3_4d69_b286_85fccba1e0cf, {
    fn IsEqualTo(other: *mut c_void, result: *mut BOOL);
    fn GetSpellingLocation(file: *mut Option<IDxcFile>, line: *mut u32, column: *mut u32, offset: *mut u32);
    fn IsNull(result: *mut BOOL);
    fn GetPresumedLocation(filename: *mut PSTR, line: *mut u32, column: *mut u32);
});

com_interface!(IDxcSourceRange, IDxcSourceRange_Vtbl, 0xf1359b36_a53f_4e81_b514_b6b84122a13f, {
    fn IsNull(value: *mut BOOL);
    fn GetStart(value: *mut Option<IDxcSourceLocation>);
    fn GetEnd(value: *mut Option<IDxcSourceLocation>);
    fn GetOffsets(start_offset: *mut u32, end_offset: *mut u32);
});

com_interface!(IDxcTranslationUnit, IDxcTranslationUnit_Vtbl, 0x9677dee0_c0e5_46a1_8b40_3db3168be63d, {
    fn GetCursor(cursor: *mut Option<IDxcCursor>);
    /// Tokens are IDxcToken (not bound).
    fn Tokenize(range: *mut c_void, tokens: *mut *mut *mut c_void, token_count: *mut u32);
    fn GetLocation(file: *mut c_void, line: u32, column: u32, result: *mut Option<IDxcSourceLocation>);
    fn GetNumDiagnostics(value: *mut u32);
    fn GetDiagnostic(index: u32, value: *mut Option<IDxcDiagnostic>);
    fn GetFile(name: PCSTR, result: *mut Option<IDxcFile>);
    fn GetFileName(result: *mut PSTR);
    fn Reparse(unsaved_files: *const *mut c_void, num_unsaved_files: u32);
    fn GetCursorForLocation(location: *mut c_void, result: *mut Option<IDxcCursor>);
    fn GetLocationForOffset(file: *mut c_void, offset: u32, result: *mut Option<IDxcSourceLocation>);
    fn GetSkippedRanges(file: *mut c_void, result_count: *mut u32, result: *mut *mut Option<IDxcSourceRange>);
    fn GetDiagnosticDetails(
        index: u32,
        options: DxcDiagnosticDisplayOptions,
        error_code: *mut u32,
        error_line: *mut u32,
        error_column: *mut u32,
        error_file: *mut BSTR,
        error_offset: *mut u32,
        error_length: *mut u32,
        error_message: *mut BSTR,
    );
    /// Inclusions are IDxcInclusion (not bound).
    fn GetInclusionList(result_count: *mut u32, result: *mut *mut *mut c_void);
    fn CodeCompleteAt(
        file_name: PCSTR,
        line: u32,
        column: u32,
        unsaved_files: *const *mut c_void,
        num_unsaved_files: u32,
        options: DxcCodeCompleteFlags,
        result: *mut Option<IDxcCodeCompleteResults>,
    );
});

com_interface!(IDxcType, IDxcType_Vtbl, 0x2ec912fd_b144_4a15_ad0d_1c5439c81e46, {
    fn GetSpelling(result: *mut PSTR);
    fn IsEqualTo(other: *mut c_void, result: *mut BOOL);
    fn GetKind(result: *mut DxcTypeKind);
});

com_interface!(IDxcUnsavedFile, IDxcUnsavedFile_Vtbl, 0x8ec00f98_07d0_4e60_9d7c_5a50b5b0017f, {
    fn GetFileName(file_name: *mut PSTR);
    fn GetContents(contents: *mut PSTR);
    fn GetLength(length: *mut u32);
});

com_interface!(IDxcCodeCompleteResults, IDxcCodeCompleteResults_Vtbl, 0x1e06466a_fd8b_45f3_a78f_8a3f76ebb552, {
    fn GetNumResults(result: *mut u32);
    fn GetResultAt(index: u32, result: *mut Option<IDxcCompletionResult>);
});

com_interface!(IDxcCompletionResult, IDxcCompletionResult_Vtbl, 0x943c0588_22d0_4784_86fc_701f802ac2b6, {
    fn GetCursorKind(result: *mut DxcCursorKind);
    fn GetCompletionString(result: *mut Option<IDxcCompletionString>);
});

com_interface!(IDxcCompletionString, IDxcCompletionString_Vtbl, 0x06b51e0f_a605_4c69_a110_cd6e14b58eec, {
    fn GetNumCompletionChunks(result: *mut u32);
    fn GetCompletionChunkKind(chunk_number: u32, result: *mut DxcCompletionChunkKind);
    fn GetCompletionChunkText(chunk_number: u32, result: *mut PSTR);
});
