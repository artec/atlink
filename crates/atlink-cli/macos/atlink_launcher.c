/*
 * ATLink.app 极轻原生 Mach-O 启动器（macOS）。
 *
 * 作用：
 *   作为 LaunchAgent 与用户看到的已签名 ATLink.app 入口，在运行前定位并严格校验
 *   `current` 指向的已验证版本二进制（versions/<ver>/darwin-<arch>/atlink），
 *   随后直接 execv 替换当前进程镜像，避免重复打包 11MB Rust 主二进制，
 *   并确保日常版本升级时无需改写 ATLink.app 内部文件，从而永久保持 Developer ID 签名完好。
 *
 * 安全不变量：
 *   1. current 必须是普通文件（拒绝符号链接）、属主为当前用户、不可 group/other 写、大小 <= 64 字节。
 *   2. current 内容必须严格匹配 ^[0-9]+\.[0-9]+\.[0-9]+$（允许末尾换行），严禁路径穿越字符。
 *   3. 目标二进制必须是普通文件（拒绝符号链接）、属主为当前用户、不可 group/other 写且可执行。
 *   4. 若 ATLink.app 位于 program/ATLink.app，仅读取同级 program/current；不读取外部未校验路径。
 */

#include <ctype.h>
#include <errno.h>
#include <limits.h>
#include <mach-o/dyld.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#if defined(__aarch64__)
#define ATLINK_PLATFORM_DIR "darwin-arm64"
#elif defined(__x86_64__)
#define ATLINK_PLATFORM_DIR "darwin-x64"
#else
#error "Unsupported macOS architecture for ATLink launcher"
#endif

static int is_strict_semver(const char *s) {
    int parts = 0;
    const char *p = s;
    if (*p == '\0') {
        return 0;
    }
    while (*p != '\0') {
        if (!isdigit((unsigned char)*p)) {
            return 0;
        }
        /* 拒绝前导零（如 01），仅允许单独的 0。 */
        if (*p == '0' && isdigit((unsigned char)p[1])) {
            return 0;
        }
        while (isdigit((unsigned char)*p)) {
            p++;
        }
        parts++;
        if (*p == '.') {
            p++;
            if (*p == '\0') {
                return 0;
            }
        } else if (*p != '\0') {
            return 0;
        }
    }
    return parts == 3;
}

static int check_owned_regular_file(const char *path, struct stat *out_st, int require_exec) {
    if (lstat(path, out_st) != 0) {
        return -1;
    }
    if (!S_ISREG(out_st->st_mode)) {
        return -1;
    }
    if (out_st->st_uid != getuid()) {
        return -1;
    }
    if ((out_st->st_mode & 0022) != 0) {
        return -1;
    }
    if (require_exec && access(path, X_OK) != 0) {
        return -1;
    }
    return 0;
}

static int read_current_version(const char *program_dir, char *buf, size_t buf_len) {
    char pointer_path[PATH_MAX];
    int n = snprintf(pointer_path, sizeof(pointer_path), "%s/current", program_dir);
    if (n <= 0 || (size_t)n >= sizeof(pointer_path)) {
        return -1;
    }
    struct stat st;
    if (check_owned_regular_file(pointer_path, &st, 0) != 0) {
        return -1;
    }
    if (st.st_size <= 0 || st.st_size > 64) {
        return -1;
    }
    FILE *fp = fopen(pointer_path, "rb");
    if (!fp) {
        return -1;
    }
    size_t read_n = fread(buf, 1, buf_len - 1, fp);
    int f_err = ferror(fp);
    fclose(fp);
    if (f_err || read_n == 0 || memchr(buf, '\0', read_n) != NULL) {
        return -1;
    }
    buf[read_n] = '\0';
    while (read_n > 0 && (buf[read_n - 1] == '\n' || buf[read_n - 1] == '\r')) {
        buf[--read_n] = '\0';
    }
    if (!is_strict_semver(buf)) {
        return -1;
    }
    return 0;
}

static int parent_dir(char *path) {
    size_t len = strlen(path);
    while (len > 1 && path[len - 1] == '/') {
        path[--len] = '\0';
    }
    char *slash = strrchr(path, '/');
    if (!slash) {
        return -1;
    }
    if (slash == path) {
        slash[1] = '\0';
    } else {
        *slash = '\0';
    }
    return 0;
}

static int has_suffix(const char *s, const char *suffix) {
    size_t slen = strlen(s);
    size_t suflen = strlen(suffix);
    if (slen < suflen) {
        return 0;
    }
    return strcmp(s + slen - suflen, suffix) == 0;
}

static int resolve_program_dir_from_exe(char *out, size_t out_len) {
    char raw[PATH_MAX];
    uint32_t size = (uint32_t)sizeof(raw);
    if (_NSGetExecutablePath(raw, &size) != 0) {
        return -1;
    }
    char resolved[PATH_MAX];
    if (!realpath(raw, resolved)) {
        return -1;
    }
    if (!has_suffix(resolved, ".app/Contents/MacOS/ATLink")) {
        return -1;
    }
    /* 从 .../ATLink.app/Contents/MacOS/ATLink 回溯 4 层到 program 目录。 */
    for (int i = 0; i < 4; i++) {
        if (parent_dir(resolved) != 0) {
            return -1;
        }
    }
    int n = snprintf(out, out_len, "%s", resolved);
    return (n > 0 && (size_t)n < out_len) ? 0 : -1;
}

static int try_exec_from_program_dir(const char *program_dir, int argc, char *argv[]) {
    char version[128];
    if (read_current_version(program_dir, version, sizeof(version)) != 0) {
        return -1;
    }
    char target[PATH_MAX];
    int n = snprintf(
        target,
        sizeof(target),
        "%s/versions/%s/%s/atlink",
        program_dir,
        version,
        ATLINK_PLATFORM_DIR
    );
    if (n <= 0 || (size_t)n >= sizeof(target)) {
        return -1;
    }
    struct stat st;
    if (check_owned_regular_file(target, &st, 1) != 0) {
        return -1;
    }
    char **new_argv = (char **)calloc((size_t)argc + 1, sizeof(char *));
    if (!new_argv) {
        return -1;
    }
    new_argv[0] = target;
    for (int i = 1; i < argc; i++) {
        new_argv[i] = argv[i];
    }
    new_argv[argc] = NULL;
    execv(target, new_argv);
    free(new_argv);
    return -1;
}

int main(int argc, char *argv[]) {
    char program_dir[PATH_MAX];

    if (resolve_program_dir_from_exe(program_dir, sizeof(program_dir)) == 0) {
        (void)try_exec_from_program_dir(program_dir, argc, argv);
        /* 若自身位于 ATLink.app bundle 内且同级存在 current 但校验失败，不再回退环境变量防劫持。 */
        char pointer_check[PATH_MAX];
        struct stat st;
        int n = snprintf(pointer_check, sizeof(pointer_check), "%s/current", program_dir);
        if (n > 0 && (size_t)n < sizeof(pointer_check) && lstat(pointer_check, &st) == 0) {
            fprintf(stderr, "[atlink] 当前版本启动校验失败，拒绝运行未验证程序。\n");
            return 1;
        }
    }

    const char *env_prog = getenv("ATLINK_PROGRAM_DIR");
    if (env_prog && env_prog[0] == '/') {
        (void)try_exec_from_program_dir(env_prog, argc, argv);
    }

    const char *env_state = getenv("ATLINK_STATE_DIR");
    if (env_state && env_state[0] == '/') {
        int sn = snprintf(program_dir, sizeof(program_dir), "%s/program", env_state);
        if (sn > 0 && (size_t)sn < sizeof(program_dir)) {
            (void)try_exec_from_program_dir(program_dir, argc, argv);
        }
    }

    const char *home = getenv("HOME");
    if (home && home[0] == '/') {
        int sn = snprintf(program_dir, sizeof(program_dir), "%s/.atlink/program", home);
        if (sn > 0 && (size_t)sn < sizeof(program_dir)) {
            (void)try_exec_from_program_dir(program_dir, argc, argv);
        }
    }

    fprintf(stderr, "[atlink] 未找到可运行的已验证 ATLink 版本，请重新运行 npx @artec/atlink。\n");
    return 1;
}
