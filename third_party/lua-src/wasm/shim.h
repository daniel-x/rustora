/* Force-included into the Lua sources for wasm32-unknown-unknown. Redirects the file, environment, clock and process
 * functions of the C library to the stubs in shim.c, so the module imports nothing from WASI. */
#ifndef RUSTORA_WASM_SHIM_H
#define RUSTORA_WASM_SHIM_H

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

FILE *rustora_fopen(const char *path, const char *mode);
FILE *rustora_freopen(const char *path, const char *mode, FILE *f);
int rustora_fclose(FILE *f);
size_t rustora_fread(void *ptr, size_t size, size_t n, FILE *f);
size_t rustora_fwrite(const void *ptr, size_t size, size_t n, FILE *f);
char *rustora_fgets(char *s, int n, FILE *f);
int rustora_getc(FILE *f);
int rustora_ungetc(int c, FILE *f);
int rustora_fputc(int c, FILE *f);
int rustora_fputs(const char *s, FILE *f);
int rustora_fprintf(FILE *f, const char *format, ...);
int rustora_fscanf(FILE *f, const char *format, ...);
int rustora_fseek(FILE *f, long offset, int whence);
long rustora_ftell(FILE *f);
int rustora_fflush(FILE *f);
int rustora_feof(FILE *f);
int rustora_ferror(FILE *f);
void rustora_clearerr(FILE *f);
int rustora_setvbuf(FILE *f, char *buf, int mode, size_t size);
char *rustora_getenv(const char *name);
int rustora_remove(const char *path);
int rustora_rename(const char *from, const char *to);
_Noreturn void rustora_exit(int status);
time_t rustora_time(time_t *t);
clock_t rustora_clock(void);

#undef stdin
#undef stdout
#undef stderr
#undef getc
#define stdin ((FILE *)0)
#define stdout ((FILE *)0)
#define stderr ((FILE *)0)
#define fopen rustora_fopen
#define freopen rustora_freopen
#define fclose rustora_fclose
#define fread rustora_fread
#define fwrite rustora_fwrite
#define fgets rustora_fgets
#define getc rustora_getc
#define ungetc rustora_ungetc
#define fputc rustora_fputc
#define fputs rustora_fputs
#define fprintf rustora_fprintf
#define fscanf rustora_fscanf
#define fseek rustora_fseek
#define ftell rustora_ftell
#define fflush rustora_fflush
#define feof rustora_feof
#define ferror rustora_ferror
#define clearerr rustora_clearerr
#define setvbuf rustora_setvbuf
#define getenv rustora_getenv
#define remove rustora_remove
#define rename rustora_rename
#define exit rustora_exit
#define time rustora_time
#define clock rustora_clock

#endif
