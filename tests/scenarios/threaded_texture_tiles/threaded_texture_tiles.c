/* Build: i686-w64-mingw32-gcc -mcrtdll=msvcrt-os -O2 -masm=intel threaded_texture_tiles.c -o threaded_texture_tiles.exe */
/* A software compositor: a pool of threads takes tiles of the frame, and an
   MMX loop samples a rotated, scaled layer into each tile with bilinear
   weights and blends it by the sample's alpha. */
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <windows.h>

enum { WIDTH = 1280, HEIGHT = 720, TILE_WIDTH = 1280, TILE_HEIGHT = 8 };
enum { TILES = WIDTH / TILE_WIDTH * (HEIGHT / TILE_HEIGHT) };
enum { TEXTURE_WIDTH = 1024, TEXTURE_HEIGHT = 600, WORKERS = 7, LAYERS = 2, FRAMES = 12 };

typedef struct { int32_t x, y; } Fixed;
typedef struct { Fixed origin, right, down; const uint32_t *texels; } Layer;

static uint32_t textures[LAYERS][TEXTURE_HEIGHT * TEXTURE_WIDTH];
static uint32_t frame[HEIGHT][WIDTH], expected[HEIGHT][WIDTH];
/* The kernel's frame holds a copy: 128 alphas, then 16 weights, four words each. */
uint16_t tables[128 + 16][4];

void __cdecl sample_tile(uint32_t *dest, int skip, const uint32_t *texels, int pitch,
                         int columns, int rows, int width, int height,
                         const Fixed *start, const Fixed *right, const Fixed *down);

__asm__(
    "  .text\n"
    ".globl _sample_tile\n"
    "_sample_tile:\n"
    "  push ebp\n"
    "  mov ebp, esp\n"
    "  sub esp, 0x4c0\n"
    "  push ebx\n"
    "  push esi\n"
    "  push edi\n"
    "  mov esi, offset _tables\n"
    "  lea edi, [ebp-0x4c0]\n"
    "  mov ecx, 0x120\n"
    "  rep movsd\n"
    "  mov eax, [ebp+0x28]\n"
    "  movq mm0, [eax]\n"
    "  movq [ebp-0x30], mm0\n"
    "  mov eax, [ebp+0x2c]\n"
    "  movq mm0, [eax]\n"
    "  movq [ebp-0x38], mm0\n"
    "  mov eax, [ebp+0x30]\n"
    "  movq mm0, [eax]\n"
    "  movq [ebp-0x40], mm0\n"
    /* One texel and one row, in bytes, as the words of a dword. */
    "  mov eax, [ebp+0x14]\n"
    "  shl eax, 16\n"
    "  or eax, 4\n"
    "  cdq\n"
    "  mov [ebp-0x28], eax\n"
    "  mov [ebp-0x24], edx\n"
    "  mov dword ptr [ebp-0x20], 0xf000\n"
    "  mov dword ptr [ebp-0x1c], 0xf000\n"
    "  pxor mm6, mm6\n"
    "  mov ecx, [ebp+0x1c]\n"
    "  mov edi, [ebp+8]\n"
    "  mov esi, [ebp+0x10]\n"
    ".L_row:\n"
    "  push ecx\n"
    "  push edi\n"
    "  push esi\n"
    "  mov ecx, [ebp+0x18]\n"
    "  movq mm7, [ebp-0x30]\n"
    "  movq mm0, [ebp-0x40]\n"
    "  paddd mm0, mm7\n"
    "  movq [ebp-0x30], mm0\n"
    ".L_pixel:\n"
    "  movq mm0, mm7\n"
    "  psrad mm0, 16\n"
    "  packssdw mm0, mm6\n"
    "  movd edx, mm0\n"
    "  pmaddwd mm0, [ebp-0x28]\n"
    "  movd ebx, mm0\n"
    "  mov eax, edx\n"
    "  sar edx, 16\n"
    "  movsx eax, ax\n"
    "  movq mm4, mm7\n"
    "  paddd mm7, [ebp-0x38]\n"
    "  pand mm4, [ebp-0x20]\n"
    "  psrlw mm4, 9\n"
    "  packssdw mm4, mm6\n"
    "  pxor mm0, mm0\n"
    "  pxor mm1, mm1\n"
    "  cmp edx, -2\n"
    "  jle .L_next\n"
    "  cmp edx, [ebp+0x24]\n"
    "  jge .L_next\n"
    "  jae .L_below\n"
    "  cmp eax, -2\n"
    "  jle .L_next\n"
    "  cmp eax, [ebp+0x20]\n"
    "  jge .L_next\n"
    "  jae .L_top_right\n"
    "  movd mm0, [esi+ebx]\n"
    ".L_top_right:\n"
    "  inc eax\n"
    "  cmp eax, [ebp+0x20]\n"
    "  jae .L_top\n"
    "  movd mm1, [esi+ebx+4]\n"
    ".L_top:\n"
    "  punpcklbw mm0, mm6\n"
    "  punpcklbw mm1, mm6\n"
    "  dec eax\n"
    ".L_below:\n"
    "  inc edx\n"
    "  pxor mm2, mm2\n"
    "  pxor mm3, mm3\n"
    "  cmp edx, [ebp+0x24]\n"
    "  jae .L_weigh\n"
    "  add ebx, [ebp+0x14]\n"
    "  cmp eax, [ebp+0x20]\n"
    "  jae .L_below_right\n"
    "  movd mm2, [esi+ebx]\n"
    ".L_below_right:\n"
    "  inc eax\n"
    "  cmp eax, [ebp+0x20]\n"
    "  jae .L_weigh\n"
    "  movd mm3, [esi+ebx+4]\n"
    ".L_weigh:\n"
    "  movd edx, mm4\n"
    "  mov eax, edx\n"
    "  and edx, 0xffff\n"
    "  shr eax, 16\n"
    "  movq mm4, [ebp+edx-0xc0]\n"
    "  movq mm5, [ebp+eax-0xc0]\n"
    "  punpcklbw mm2, mm6\n"
    "  punpcklbw mm3, mm6\n"
    "  psubw mm0, mm1\n"
    "  psllw mm0, 4\n"
    "  pmulhw mm0, mm4\n"
    "  paddw mm0, mm1\n"
    "  psubw mm2, mm3\n"
    "  psllw mm2, 4\n"
    "  pmulhw mm2, mm4\n"
    "  paddw mm2, mm3\n"
    "  psubw mm0, mm2\n"
    "  psllw mm0, 4\n"
    "  pmulhw mm0, mm5\n"
    "  paddw mm0, mm2\n"
    "  movq mm2, mm0\n"
    "  packuswb mm2, mm6\n"
    "  movd eax, mm2\n"
    "  shr eax, 25\n"
    "  je .L_next\n"
    "  movd mm1, [edi]\n"
    "  punpcklbw mm1, mm6\n"
    "  psubw mm0, mm1\n"
    "  pmullw mm0, [ebp+eax*8-0x4c0]\n"
    "  psraw mm0, 7\n"
    "  paddw mm0, mm1\n"
    "  packuswb mm0, mm6\n"
    "  movd [edi], mm0\n"
    ".L_next:\n"
    "  add edi, 4\n"
    "  dec ecx\n"
    "  jne .L_pixel\n"
    "  pop esi\n"
    "  pop edi\n"
    "  pop ecx\n"
    "  add edi, [ebp+0xc]\n"
    "  dec ecx\n"
    "  jne .L_row\n"
    "  emms\n"
    "  pop edi\n"
    "  pop esi\n"
    "  pop ebx\n"
    "  leave\n"
    "  ret\n"
);

static const Layer *layer;
static volatile LONG taken;
static volatile int quit;
static HANDLE go[WORKERS], done[WORKERS];

static Fixed at(const Layer *l, int x, int y)
{
    return (Fixed){ l->origin.x + x * l->right.x + y * l->down.x,
                    l->origin.y + x * l->right.y + y * l->down.y };
}

static void take_tiles(void)
{
    LONG tile;
    while ((tile = InterlockedIncrement(&taken) - 1) < TILES) {
        int x = tile % (WIDTH / TILE_WIDTH) * TILE_WIDTH;
        int y = tile / (WIDTH / TILE_WIDTH) * TILE_HEIGHT;
        Fixed start = at(layer, x, y);
        /* The rows of the tile restore EDI, so the skip is a whole pitch. */
        sample_tile(&frame[y][x], WIDTH * 4, layer->texels, TEXTURE_WIDTH * 4,
                    TILE_WIDTH, TILE_HEIGHT, TEXTURE_WIDTH, TEXTURE_HEIGHT,
                    &start, &layer->right, &layer->down);
    }
}

static DWORD WINAPI worker(void *index)
{
    int id = (int)(INT_PTR)index;
    for (;;) {
        WaitForSingleObject(go[id], INFINITE);
        if (quit) return 0;
        take_tiles();
        SetEvent(done[id]);
    }
}

static void compose(const Layer *l)
{
    layer = l;
    taken = 0;
    for (int i = 0; i < WORKERS; i++) SetEvent(go[i]);
    take_tiles();
    WaitForMultipleObjects(WORKERS, done, TRUE, INFINITE);
}

static int texel(const Layer *l, int x, int y, int channel)
{
    if (x < 0 || x >= TEXTURE_WIDTH || y < 0 || y >= TEXTURE_HEIGHT) return 0;
    return l->texels[y * TEXTURE_WIDTH + x] >> 8 * channel & 0xff;
}

static int mix(int a, int b, int weight)
{
    return b + ((a - b) * 16 * weight >> 16);
}

static uint32_t reference(const Layer *l, int px, int py, uint32_t under)
{
    Fixed p = at(l, px, py);
    int x = p.x >> 16, y = p.y >> 16, color[4];
    int wx = tables[128 + (p.x >> 12 & 15)][0], wy = tables[128 + (p.y >> 12 & 15)][0];
    if (x <= -2 || x >= TEXTURE_WIDTH || y <= -2 || y >= TEXTURE_HEIGHT) return under;
    for (int c = 0; c < 4; c++)
        color[c] = mix(mix(texel(l, x, y, c), texel(l, x + 1, y, c), wx),
                       mix(texel(l, x, y + 1, c), texel(l, x + 1, y + 1, c), wx), wy);
    int alpha = tables[color[3] >> 1][0];
    if (color[3] >> 1 == 0) return under;
    uint32_t result = 0;
    for (int c = 0; c < 4; c++) {
        int old = under >> 8 * c & 0xff;
        result |= (uint32_t)(old + ((color[c] - old) * alpha >> 7)) << 8 * c;
    }
    return result;
}

int main(void)
{
    HANDLE threads[WORKERS];
    Layer layers[LAYERS];
    for (int i = 0; i < 128; i++)
        for (int c = 0; c < 4; c++) tables[i][c] = (uint16_t)(i == 127 ? 128 : i);
    for (int i = 0; i < 16; i++)
        for (int c = 0; c < 4; c++) tables[128 + i][c] = (uint16_t)((16 - i) << 8);
    for (int l = 0; l < LAYERS; l++)
        for (int y = 0; y < TEXTURE_HEIGHT; y++)
            for (int x = 0; x < TEXTURE_WIDTH; x++) {
                uint32_t color = (uint32_t)(x * 7 + y * 13 + l * 91) * 0x010307u & 0xffffff;
                uint32_t alpha = l == 0 ? 0xff : (uint32_t)(x + y) & 0xff;
                textures[l][y * TEXTURE_WIDTH + x] = alpha << 24 | color;
            }
    for (int i = 0; i < WORKERS; i++) {
        go[i] = CreateEventA(NULL, FALSE, FALSE, NULL);
        done[i] = CreateEventA(NULL, FALSE, FALSE, NULL);
        threads[i] = CreateThread(NULL, 0, worker, (void *)(INT_PTR)i, 0, NULL);
        if (!go[i] || !done[i] || !threads[i]) return 2;
    }

    for (int f = 0; f < FRAMES; f++) {
        /* The layers turn in opposite directions and leave the frame's edges. */
        for (int l = 0; l < LAYERS; l++) {
            int turn = (l ? -1 : 1) * (4000 + 700 * f), scale = 50000 - 900 * f;
            layers[l] = (Layer){ { -0x18000 - turn * 300, -0x28000 - turn * 200 },
                                 { scale, turn }, { -turn, scale }, textures[l] };
        }
        memset(frame, 0, sizeof(frame));
        for (int l = 0; l < LAYERS; l++) compose(&layers[l]);
    }
    quit = 1;
    for (int i = 0; i < WORKERS; i++) SetEvent(go[i]);
    WaitForMultipleObjects(WORKERS, threads, TRUE, INFINITE);

    for (int l = 0; l < LAYERS; l++)
        for (int y = 0; y < HEIGHT; y++)
            for (int x = 0; x < WIDTH; x++)
                expected[y][x] = reference(&layers[l], x, y, expected[y][x]);
    if (memcmp(frame, expected, sizeof(frame)) != 0) return 3;
    FILE *output = fopen("threaded-texture-tiles.bin", "wb");
    if (!output) return 4;
    size_t written = fwrite(frame, 1, sizeof(frame), output);
    return fclose(output) == 0 && written == sizeof(frame) ? 0 : 5;
}
