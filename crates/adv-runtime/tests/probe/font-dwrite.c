/* Build: i686-w64-mingw32-gcc -O2 -Wall font-dwrite.c -o font-dwrite.exe -ldwrite -ld2d1 -lole32 -luuid -lgdi32 -luser32 */
/* CFF outline and glyph-run analysis through Wine's DirectWrite PE frontend. */
#define COBJMACROS
#include <windows.h>
#include <initguid.h>
#include <d2d1.h>
#include <dwrite_3.h>
#include <stdio.h>
#include "text-phase.h"
static UINT points,figures;
static HRESULT WINAPI query(IUnknown *self,REFIID iid,void **out){(void)iid;*out=self;return S_OK;}
static ULONG WINAPI ref(IUnknown *self){(void)self;return 2;}
static void WINAPI fill(ID2D1SimplifiedGeometrySink *self,D2D1_FILL_MODE mode){(void)self;(void)mode;}
static void WINAPI flags(ID2D1SimplifiedGeometrySink *self,D2D1_PATH_SEGMENT mode){(void)self;(void)mode;}
static void WINAPI begin(ID2D1SimplifiedGeometrySink *self,D2D1_POINT_2F point,D2D1_FIGURE_BEGIN mode){(void)self;(void)point;(void)mode;figures++;}
static void WINAPI lines(ID2D1SimplifiedGeometrySink *self,const D2D1_POINT_2F *p,UINT n){(void)self;(void)p;points+=n;}
static void WINAPI beziers(ID2D1SimplifiedGeometrySink *self,const D2D1_BEZIER_SEGMENT *p,UINT n){(void)self;(void)p;points+=n*3;}
static void WINAPI end(ID2D1SimplifiedGeometrySink *self,D2D1_FIGURE_END mode){(void)self;(void)mode;}
static HRESULT WINAPI close_sink(ID2D1SimplifiedGeometrySink *self){(void)self;return S_OK;}
static const ID2D1SimplifiedGeometrySinkVtbl vtbl={{query,ref,ref},fill,flags,begin,lines,beziers,end,close_sink};

struct text_target {
    IDWriteBitmapRenderTarget *bitmap;
    unsigned draws;
};

static HRESULT WINAPI pixel_snapping(IDWriteTextRenderer *self, void *context, BOOL *disabled)
{
    (void)self;
    (void)context;
    *disabled = TRUE;
    return S_OK;
}

static HRESULT WINAPI draw_run(IDWriteTextRenderer *self, void *context, FLOAT x, FLOAT y,
                               DWRITE_MEASURING_MODE mode, const DWRITE_GLYPH_RUN *run,
                               const DWRITE_GLYPH_RUN_DESCRIPTION *description, IUnknown *effect)
{
    (void)self;
    (void)description;
    (void)effect;
    struct text_target *target = context;
    target->draws++;
    return IDWriteBitmapRenderTarget_DrawGlyphRun(target->bitmap, x, y, mode, run, NULL,
                                                  RGB(255, 255, 255), NULL);
}

static int layout_case(IDWriteFactory *factory)
{
    static const IDWriteTextRendererVtbl renderer_vtbl = {
        .IsPixelSnappingDisabled = pixel_snapping,
        .DrawGlyphRun = draw_run,
    };
    IDWriteTextRenderer renderer = {&renderer_vtbl};
    IDWriteTextFormat *format;
    IDWriteTextLayout *measurement, *layout;
    IDWriteGdiInterop *interop;
    IDWriteFactory5 *factory5;
    IDWriteFontCollection1 *collection;
    IDWriteFontSetBuilder1 *builder;
    IDWriteFontSet *set;
    IDWriteFontFile *font;
    WCHAR path[MAX_PATH];
    GetFullPathNameW(L"cff.otf", MAX_PATH, path, NULL);
    if (FAILED(IDWriteFactory_QueryInterface(factory, &IID_IDWriteFactory5, (void **)&factory5)) ||
        FAILED(IDWriteFactory_CreateFontFileReference(factory, path, NULL, &font)) ||
        FAILED(IDWriteFactory5_CreateFontSetBuilder(factory5, &builder)) ||
        FAILED(IDWriteFontSetBuilder1_AddFontFile(builder, font)) ||
        FAILED(IDWriteFontSetBuilder1_CreateFontSet(builder, &set)) ||
        FAILED(IDWriteFactory3_CreateFontCollectionFromFontSet((IDWriteFactory3 *)factory5,
                                                                set, &collection)))
        return 23;
    struct text_target target = {0};
    if (FAILED(IDWriteFactory_CreateTextFormat(factory, L"ADV Japanese CFF Fixture",
                                               (IDWriteFontCollection *)collection, DWRITE_FONT_WEIGHT_NORMAL,
                                               DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL,
                                               14.0f, L"en-us", &format)) ||
        FAILED(IDWriteFactory_GetGdiInterop(factory, &interop)) ||
        FAILED(IDWriteGdiInterop_CreateBitmapRenderTarget(interop, NULL, 180, 80, &target.bitmap)))
        return 20;
    DWRITE_TEXT_METRICS metrics;
    HRESULT result = IDWriteFactory_CreateTextLayout(factory, L"\x3043\x3042", 2, format,
                                                     150, 32, &measurement);
    if (FAILED(result)) {
        printf("CreateTextLayout: %08lx\n", (unsigned long)result);
        return 21;
    }
    result = IDWriteTextLayout_GetMetrics(measurement, &metrics);
    if (FAILED(result) || metrics.width <= 0) {
        printf("GetMetrics: %08lx, width %.2f\n", (unsigned long)result, metrics.width);
        return 21;
    }
    if (FAILED(IDWriteFactory_CreateTextLayout(factory, L"\x3042\x3043\x3042\x3043Z", 4,
                                               format, 150, 32, &layout)) ||
        FAILED(IDWriteTextLayout_Draw(layout, &target, &renderer, 4, 35)) || !target.draws)
        return 22;
    HWND window = CreateWindowExW(0, L"STATIC", L"", WS_POPUP | WS_VISIBLE,
                                  0, 0, 180, 80, NULL, NULL, NULL, NULL);
    HDC screen = GetDC(window);
    HDC memory = IDWriteBitmapRenderTarget_GetMemoryDC(target.bitmap);
    if (!window || !screen || !BitBlt(screen, 0, 0, 180, 80, memory, 0, 0, SRCCOPY))
        return 24;
    GdiFlush();
    text_phase_frame(1);
    Sleep(1);
    ReleaseDC(window, screen);
    DestroyWindow(window);
    IDWriteTextLayout_Release(layout);
    IDWriteTextLayout_Release(measurement);
    IDWriteBitmapRenderTarget_Release(target.bitmap);
    IDWriteGdiInterop_Release(interop);
    IDWriteTextFormat_Release(format);
    IDWriteFontCollection1_Release(collection);
    IDWriteFontSet_Release(set);
    IDWriteFontSetBuilder1_Release(builder);
    IDWriteFontFile_Release(font);
    IDWriteFactory5_Release(factory5);
    return 0;
}

int main(void){
 IDWriteFactory *factory=0;IDWriteFontFile *file=0;IDWriteFontFace *face=0;IDWriteGlyphRunAnalysis *analysis=0;
 WCHAR path[MAX_PATH];GetFullPathNameW(L"cff.otf",MAX_PATH,path,0);
 if(FAILED(DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED,&IID_IDWriteFactory,(IUnknown**)&factory)))return 1;
 if (GetFileAttributesA("text-hook-host-dwrite") != INVALID_FILE_ATTRIBUTES) {
     int result = layout_case(factory);
     IDWriteFactory_Release(factory);
     return result;
 }
 if(FAILED(IDWriteFactory_CreateFontFileReference(factory,path,0,&file)))return 2;
 BOOL supported=FALSE;DWRITE_FONT_FILE_TYPE ft;DWRITE_FONT_FACE_TYPE type;UINT32 count=0;
 if(FAILED(IDWriteFontFile_Analyze(file,&supported,&ft,&type,&count))||!supported)return 3;
 if(FAILED(IDWriteFactory_CreateFontFace(factory,type,1,&file,0,DWRITE_FONT_SIMULATIONS_NONE,&face)))return 4;
 UINT32 character=0x3042;UINT16 glyph=0;IDWriteFontFace_GetGlyphIndices(face,&character,1,&glyph);if(!glyph)return 5;
 ID2D1SimplifiedGeometrySink sink={&vtbl};
 HRESULT hr=IDWriteFontFace_GetGlyphRunOutline(face,24,&glyph,0,0,1,FALSE,FALSE,&sink);
 if(FAILED(hr)||!points||!figures)return 6;
 FLOAT advance=24;DWRITE_GLYPH_RUN run={face,24,1,&glyph,&advance,0,FALSE,0};
 if(FAILED(IDWriteFactory_CreateGlyphRunAnalysis(factory,&run,1.0f,0,DWRITE_RENDERING_MODE_ALIASED,DWRITE_MEASURING_MODE_NATURAL,0,0,&analysis)))return 7;
 RECT bounds;if(FAILED(IDWriteGlyphRunAnalysis_GetAlphaTextureBounds(analysis,DWRITE_TEXTURE_ALIASED_1x1,&bounds)))return 8;
 UINT size=(bounds.right-bounds.left)*(bounds.bottom-bounds.top);if(!size)return 9;BYTE *bitmap=HeapAlloc(GetProcessHeap(),HEAP_ZERO_MEMORY,size);
 if(FAILED(IDWriteGlyphRunAnalysis_CreateAlphaTexture(analysis,DWRITE_TEXTURE_ALIASED_1x1,&bounds,bitmap,size)))return 10;
 UINT ink=0;for(UINT i=0;i<size;i++)ink+=bitmap[i]!=0;if(!ink)return 11;
 IDWriteGlyphRunAnalysis *aa=0;
 if(FAILED(IDWriteFactory_CreateGlyphRunAnalysis(factory,&run,1.0f,0,DWRITE_RENDERING_MODE_NATURAL,DWRITE_MEASURING_MODE_NATURAL,0,0,&aa)))return 13;
 RECT gray;if(FAILED(IDWriteGlyphRunAnalysis_GetAlphaTextureBounds(aa,DWRITE_TEXTURE_CLEARTYPE_3x1,&gray)))return 14;
 UINT pitch=3*(gray.right-gray.left),rows=gray.bottom-gray.top;
 BYTE coverage[4096];
 if(!pitch||!rows||pitch*rows>sizeof(coverage)||
    FAILED(IDWriteGlyphRunAnalysis_CreateAlphaTexture(aa,DWRITE_TEXTURE_CLEARTYPE_3x1,&gray,coverage,pitch*rows)))return 15;
 UINT first=rows,last=0;BOOL intermediate=FALSE;
 for(UINT y=0;y<rows;y++)for(UINT x=0;x<pitch;x++){
  BYTE sample=coverage[y*pitch+x];
  if(sample){if(y<first)first=y;if(y>last)last=y;if(sample!=255)intermediate=TRUE;}
 }
 if(!intermediate||last-first+1<(bounds.bottom-bounds.top)-2)return 16;
 IDWriteGlyphRunAnalysis_Release(aa);
 const FLOAT origins[]={0.5f,-1.5f};
 const INT shifts[]={1,-1};
 for(UINT i=0;i<2;i++){
  RECT shifted;
  if(FAILED(IDWriteFactory_CreateGlyphRunAnalysis(factory,&run,1.0f,0,DWRITE_RENDERING_MODE_NATURAL,DWRITE_MEASURING_MODE_NATURAL,0,origins[i],&aa)))return 17;
  if(FAILED(IDWriteGlyphRunAnalysis_GetAlphaTextureBounds(aa,DWRITE_TEXTURE_CLEARTYPE_3x1,&shifted))||
     shifted.top!=gray.top+shifts[i]||shifted.bottom!=gray.bottom+shifts[i])return 18;
  IDWriteGlyphRunAnalysis_Release(aa);
 }
 FILE *out=fopen("font-dwrite.bin","wb");if(!out)return 12;fwrite(&figures,4,1,out);fwrite(&points,4,1,out);fwrite(&bounds,sizeof(bounds),1,out);fwrite(&size,4,1,out);fwrite(bitmap,1,size,out);fclose(out);
 HeapFree(GetProcessHeap(),0,bitmap);IDWriteGlyphRunAnalysis_Release(analysis);IDWriteFontFace_Release(face);IDWriteFontFile_Release(file);IDWriteFactory_Release(factory);return 0;
}
