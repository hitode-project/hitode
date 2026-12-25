/* Build: i686-w64-mingw32-gcc -O2 -Wall drawtext-lines.c -o drawtext-lines.exe -lgdi32 -luser32 */
/* Authored A/W paragraph oracle: no sample input. One small popup receives text.
 * Outputs drawtext-lines.bin with return values, unchanged rectangles and
 * RGB hashes of a selected DIB; native cursor and settings are untouched. */
#include <windows.h>
static DWORD values[1024],used;
static void put(DWORD value){values[used++]=value;}
static HDC dc;static DWORD *pixels;
static void wipe(void){GdiFlush();for(UINT p=0;p<96*64;p++)pixels[p]=0;}
static void draw(HDC to,int x,const WCHAR *text,int count,const INT *dx){if(!ExtTextOutW(to,x,0,0,NULL,text,count,dx))ExitProcess(7);GdiFlush();}
static void keep(DWORD *image){GdiFlush();for(UINT p=0;p<96*64;p++)image[p]=pixels[p]&0xffffff;wipe();}
static UINT ink(const DWORD *image){UINT count=0;for(UINT p=0;p<96*64;p++)count+=image[p]!=0;return count;}
static BOOL same(const DWORD *a,const DWORD *b,UINT width){for(UINT p=0;p<96*64;p++)if(p%96<width&&a[p]!=b[p])return FALSE;return TRUE;}
int main(void){
 dc=CreateCompatibleDC(0);BITMAPINFO info={0};info.bmiHeader.biSize=40;info.bmiHeader.biWidth=96;info.bmiHeader.biHeight=-64;info.bmiHeader.biPlanes=1;info.bmiHeader.biBitCount=32;HBITMAP bitmap=CreateDIBSection(dc,&info,DIB_RGB_COLORS,(void**)&pixels,0,0);if(!dc||!bitmap)ExitProcess(1);HGDIOBJ old=SelectObject(dc,bitmap);
 HFONT font=CreateFontA(-16,0,0,0,400,0,0,0,DEFAULT_CHARSET,0,0,NONANTIALIASED_QUALITY,0,"Arial");HGDIOBJ previous=SelectObject(dc,font);SetTextColor(dc,RGB(240,220,200));SetBkMode(dc,TRANSPARENT);
 const char *a[]={"AB","AB\r\nCD","AB\nCD","AB\rCD","AB\r\nCD\r\n","AB&&CD\r\nEF","AB\r\nCD","AB\r\nCD\r\n\r\n","AB\r\n","\r\n","AB\r\nCD"};
 const WCHAR *w[]={L"AB",L"AB\r\nCD",L"AB\nCD",L"AB\rCD",L"AB\r\nCD\r\n",L"AB&&CD\r\nEF",L"AB\r\nCD",L"AB\r\nCD\r\n\r\n",L"AB\r\n",L"\r\n",L"AB\r\nCD"};
 for(UINT front=0;front<2;front++)for(UINT n=0;n<11;n++)for(UINT clipped=0;clipped<2;clipped++){
  for(UINT p=0;p<96*64;p++)pixels[p]=0x00335577;
  RECT r={3,4,90,clipped?18:60};UINT flags=n==6?DT_EXTERNALLEADING:0;if(n==5)flags|=DT_NOPREFIX;if(n==10)flags|=DT_NOCLIP;
  put(front?DrawTextW(dc,w[n],-1,&r,flags):DrawTextA(dc,a[n],-1,&r,flags));GdiFlush();put(r.left);put(r.top);put(r.right);put(r.bottom);
  DWORD hash=2166136261u,changed=0;for(UINT p=0;p<96*64;p++){DWORD rgb=pixels[p]&0xffffff;hash=(hash^rgb)*16777619u;if(rgb!=0x00335577)changed++;}put(hash);put(changed);
 }
 /* spec: WIN32-GDI-10 */
 const WCHAR lone[]={0xdda5,'A',0xd840};SIZE all,first,letter,last;RECT box={0,0,96,64};INT ends[3];
 if(!GetTextExtentPoint32W(dc,lone,3,&all)||!GetTextExtentPoint32W(dc,lone,1,&first)||!GetTextExtentPoint32W(dc,L"A",1,&letter)||!GetTextExtentPoint32W(dc,lone+2,1,&last))ExitProcess(3);
 if(first.cx<=0||first.cx!=last.cx||all.cx!=first.cx+letter.cx+last.cx)ExitProcess(4);
 if(!GetTextExtentExPointW(dc,lone,3,0,NULL,ends,&all)||ends[0]!=first.cx||ends[1]!=first.cx+letter.cx||ends[2]!=all.cx)ExitProcess(5);
 if(!DrawTextW(dc,lone,3,&box,DT_SINGLELINE|DT_NOPREFIX|DT_CALCRECT)||box.right<letter.cx)ExitProcess(6);
 static DWORD whole[96*64],parts[96*64],one[96*64];SetTextColor(dc,RGB(255,255,255));wipe();
 draw(dc,0,lone,1,NULL);keep(one);if(!ink(one))ExitProcess(8);
 draw(dc,0,L"A",1,NULL);keep(parts);UINT plain=ink(parts);
 draw(dc,0,lone,3,NULL);keep(whole);
 draw(dc,0,lone,1,NULL);draw(dc,first.cx,L"A",1,NULL);draw(dc,first.cx+letter.cx,lone+2,1,NULL);keep(parts);
 if(!same(whole,parts,96))ExitProcess(9);
 /* DrawTextW may leave an unpaired surrogate blank, but not the letter. */
 SetRect(&box,0,0,96,64);TEXTMETRICW metrics;GetTextMetricsW(dc,&metrics);
 if(DrawTextW(dc,lone,3,&box,DT_SINGLELINE|DT_NOPREFIX)!=metrics.tmHeight||box.right!=96||box.bottom!=64)ExitProcess(10);
 keep(whole);if(ink(whole)<plain)ExitProcess(11);
 /* A pair is one glyph, and moves the next one by both of its advances.
  * Beside a pair, Windows leaves the unpaired unit at 45 blank. */
 const WCHAR mixed[]={0xd840,0xdc00,'A',0xdda5};const INT dx[]={7,20,18,20};SIZE pair;
 draw(dc,0,mixed,4,dx);keep(whole);
 draw(dc,0,mixed,2,NULL);draw(dc,27,mixed+2,1,NULL);keep(parts);
 if(!ink(parts)||!same(whole,parts,45))ExitProcess(12);
 HWND window=CreateWindowExW(WS_EX_TOPMOST,L"static",L"",WS_POPUP|WS_VISIBLE,0,0,96,64,NULL,NULL,NULL,NULL);HDC screen=GetDC(window);if(!window||!screen)ExitProcess(13);
 SelectObject(screen,font);SetTextColor(screen,RGB(255,255,255));SetBkMode(screen,TRANSPARENT);PatBlt(screen,0,0,96,64,BLACKNESS);
 draw(screen,0,mixed,4,dx);if(!BitBlt(dc,0,0,96,64,screen,0,0,SRCCOPY))ExitProcess(14);keep(parts);
 if(!same(whole,parts,96))ExitProcess(15);
 ReleaseDC(window,screen);DestroyWindow(window);
 /* Fitting and ellipses never separate a pair. */
 INT fit;if(!GetTextExtentPoint32W(dc,mixed,2,&pair)||!GetTextExtentExPointW(dc,mixed,2,pair.cx-1,&fit,NULL,&all)||fit!=0||!GetTextExtentExPointW(dc,mixed,2,pair.cx,&fit,NULL,&all)||fit!=2)ExitProcess(16);
 for(int width=16;width<90;width++)for(int mode=0;mode<3;mode++){
  WCHAR text[32]=L"A\xd840\xdc00\xd840\xdc00\xd840\xdc00\xd840\xdc00";const UINT ellipsis[]={DT_WORD_ELLIPSIS,DT_END_ELLIPSIS,DT_PATH_ELLIPSIS};
  SetRect(&box,0,0,width,64);if(!DrawTextW(dc,text,-1,&box,DT_SINGLELINE|DT_NOPREFIX|DT_MODIFYSTRING|ellipsis[mode]))ExitProcess(17);
  for(int i=0;text[i];i++)if((text[i]==0xd840)!=(text[i+1]==0xdc00))ExitProcess(18);
 }
 /* Placement returns the units it received. */
 WCHAR placed[3]={0};WORD glyphs[3]={0};GCP_RESULTSW results={sizeof results};results.lpOutString=placed;results.lpGlyphs=glyphs;results.nGlyphs=3;
 if(!GetCharacterPlacementW(dc,lone,3,0,&results,0)||results.nGlyphs!=3||placed[0]!=lone[0]||placed[1]!=lone[1]||placed[2]!=lone[2])ExitProcess(19);
 SelectObject(dc,previous);DeleteObject(font);SelectObject(dc,old);DeleteObject(bitmap);DeleteDC(dc);HANDLE file=CreateFileA("drawtext-lines.bin",GENERIC_WRITE,0,0,CREATE_ALWAYS,0,0);DWORD bytes;if(file==INVALID_HANDLE_VALUE||!WriteFile(file,values,used*4,&bytes,0)||bytes!=used*4)ExitProcess(2);CloseHandle(file);ExitProcess(0);
}
