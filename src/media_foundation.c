#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <delayimp.h>
#include <string.h>

static const char mf_dll[] = "mfplat.dll";
static HMODULE mf_module;

static FARPROC WINAPI use_system_mf(unsigned notification, PDelayLoadInfo info) {
    if (notification == dliNotePreLoadLibrary && strcmp(info->szDll, mf_dll) == 0) {
        return (FARPROC)mf_module;
    }
    return NULL;
}

const PfnDliHook __pfnDliNotifyHook2 = use_system_mf;

static int filter_delay_load_error(DWORD code) {
    return code == VcppException(ERROR_SEVERITY_ERROR, ERROR_MOD_NOT_FOUND) ||
           code == VcppException(ERROR_SEVERITY_ERROR, ERROR_PROC_NOT_FOUND)
        ? EXCEPTION_EXECUTE_HANDLER : EXCEPTION_CONTINUE_SEARCH;
}

// Called once, before the Media Foundation backend is allowed to use the imports.
int mihari_media_foundation_available(void) {
    // A missing DLL is normal on Windows N. Never fall back to the delay-load
    // helper's ordinary DLL search path. Keep the module alive for the bound IAT.
    mf_module = LoadLibraryExA(mf_dll, NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!mf_module) {
        return 0;
    }

    // Resolve the actual linker-generated import table, not a second list of
    // symbols. A missing export must not throw through Rust decoder frames.
    __try {
        return SUCCEEDED(__HrLoadAllImportsForDll(mf_dll));
    } __except (filter_delay_load_error(GetExceptionCode())) {
        return 0;
    }
}
