/* Stubs for shim.h: files never open, writes are dropped, the environment is empty and the clock stands at 0. */
#include "shim.h"

FILE *rustora_fopen(const char *path, const char *mode) { (void)path; (void)mode; errno = ENOENT; return NULL; }
FILE *rustora_freopen(const char *path, const char *mode, FILE *f) { (void)path; (void)mode; (void)f; errno = ENOENT; return NULL; }
int rustora_fclose(FILE *f) { (void)f; return 0; }
size_t rustora_fread(void *ptr, size_t size, size_t n, FILE *f) { (void)ptr; (void)size; (void)n; (void)f; return 0; }
size_t rustora_fwrite(const void *ptr, size_t size, size_t n, FILE *f) { (void)ptr; (void)size; (void)f; return n; }
char *rustora_fgets(char *s, int n, FILE *f) { (void)s; (void)n; (void)f; return NULL; }
int rustora_getc(FILE *f) { (void)f; return EOF; }
int rustora_ungetc(int c, FILE *f) { (void)c; (void)f; return EOF; }
int rustora_fputc(int c, FILE *f) { (void)f; return c; }
int rustora_fputs(const char *s, FILE *f) { (void)s; (void)f; return 0; }
int rustora_fprintf(FILE *f, const char *format, ...) { (void)f; (void)format; return 0; }
int rustora_fscanf(FILE *f, const char *format, ...) { (void)f; (void)format; return EOF; }
int rustora_fseek(FILE *f, long offset, int whence) { (void)f; (void)offset; (void)whence; errno = EBADF; return -1; }
long rustora_ftell(FILE *f) { (void)f; errno = EBADF; return -1; }
int rustora_fflush(FILE *f) { (void)f; return 0; }
int rustora_feof(FILE *f) { (void)f; return 1; }
int rustora_ferror(FILE *f) { (void)f; return 0; }
void rustora_clearerr(FILE *f) { (void)f; }
int rustora_setvbuf(FILE *f, char *buf, int mode, size_t size) { (void)f; (void)buf; (void)mode; (void)size; return -1; }
char *rustora_getenv(const char *name) { (void)name; return NULL; }
int rustora_remove(const char *path) { (void)path; errno = ENOENT; return -1; }
int rustora_rename(const char *from, const char *to) { (void)from; (void)to; errno = ENOENT; return -1; }
_Noreturn void rustora_exit(int status) { (void)status; __builtin_trap(); }
time_t rustora_time(time_t *t) { if (t) *t = 0; return 0; }
clock_t rustora_clock(void) { return 0; }
