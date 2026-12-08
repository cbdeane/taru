// SPDX-License-Identifier: GPL-2.0-only
// Minimal CO-RE declarations: Clang relocates the field accesses using kernel BTF.
typedef unsigned int u32;
typedef unsigned long long u64;
#define SEC(name) __attribute__((section(name), used))
#define U32_FIELD(name, value) int (*name)[value]
#define TYPE_FIELD(name, value) value *name

struct super_block { u32 s_dev; } __attribute__((preserve_access_index));
struct inode {
    unsigned long i_ino;
    struct super_block *i_sb;
} __attribute__((preserve_access_index));
struct file {
    struct inode *f_inode;
    u32 f_mode;
} __attribute__((preserve_access_index));

struct configuration {
    u64 managed_cgroup;
    u64 inode;
    u32 device;
    u32 depth;
    u64 schema;
};

#define MAX_RESOURCES 64
struct file_identity {
    u64 inode;
    u32 device;
    u32 reserved;
};

struct protected_resource {
    u32 slot;
    char name[64];
};

#define LEASE_NS 30000000000ULL
#define PENDING (1ULL << 63)
#define PERMANENT ((u64)-1)

struct rule {
    u64 deadline;
    u64 ceiling;
};

// BPF UAPI map types: HASH=1, ARRAY=2, HASH_OF_MAPS=13.
struct {
    U32_FIELD(type, 2);
    U32_FIELD(max_entries, 1);
    TYPE_FIELD(key, u32);
    TYPE_FIELD(value, struct configuration);
} settings SEC(".maps");

struct {
    U32_FIELD(type, 1);
    U32_FIELD(max_entries, MAX_RESOURCES);
    U32_FIELD(key_size, sizeof(struct file_identity));
    U32_FIELD(value_size, sizeof(struct protected_resource));
} protected_files SEC(".maps");

struct rule_map {
    U32_FIELD(type, 1);
    U32_FIELD(max_entries, MAX_RESOURCES);
    U32_FIELD(key_size, sizeof(u32));
    U32_FIELD(value_size, sizeof(struct rule));
};

struct {
    U32_FIELD(type, 13);
    U32_FIELD(max_entries, 64);
    TYPE_FIELD(key, u64);
    struct rule_map *values[];
} tenant_rules SEC(".maps");

static void *(*map_lookup)(void *, const void *) = (void *)1;
static u64 (*ancestor_cgroup)(u32) = (void *)123;
static u64 (*monotonic_ns)(void) = (void *)5;

SEC("lsm/file_open")
int taru_open_v4(u64 *ctx)
{
    int previous = (int)ctx[1];
    if (previous)
        return previous;

    u32 key = 0;
    struct configuration *config = map_lookup(&settings, &key);
    if (!config || ancestor_cgroup(config->depth) != config->managed_cgroup)
        return 0;

    struct file *file = (void *)ctx[0];
    if (!(file->f_mode & 1)) // FMODE_READ
        return 0;
    struct inode *inode = file->f_inode;
    struct file_identity identity = { .inode = inode->i_ino, .device = inode->i_sb->s_dev };
    struct protected_resource *resource = map_lookup(&protected_files, &identity);
    if (!resource)
        return 0;
    key = resource->slot;

    // A workload's direct-child cgroup is its identity; descendants inherit it.
    u64 workload = ancestor_cgroup(config->depth + 1);
    void *rules = map_lookup(&tenant_rules, &workload);
    if (!rules)
        return -13; // EACCES
    struct rule *rule = map_lookup(rules, &key);
    if (!rule)
        return -13;
    for (int attempt = 0; attempt < 3; attempt++) {
        u64 state = *(volatile u64 *)&rule->deadline;
        if (state == PERMANENT)
            return 0;
        if (state == 0)
            return -13;
        if (monotonic_ns() < (state & ~PENDING))
            return 0;
        // Seal an observed lapse. A renewal in flight cannot undo it.
        if (__sync_val_compare_and_swap(&rule->deadline, state, 0) == state)
            return -13;
    }
    return -13;
}

struct renewal {
    u64 workload;
    u32 resource;
};

SEC("syscall")
int taru_renew(struct renewal *request)
{
    u64 id = request->workload;
    void *rules = map_lookup(&tenant_rules, &id);
    if (!rules)
        return 1;
    u32 key = request->resource;
    struct rule *rule = map_lookup(rules, &key);
    if (!rule || !rule->ceiling)
        return 1;
    u64 old = *(volatile u64 *)&rule->deadline;
    if (!old || (old & PENDING))
        return 1;
    u64 pending = old | PENDING;
    if (__sync_val_compare_and_swap(&rule->deadline, old, pending) != old)
        return 1;

    // Sample AFTER reserving the transition. A broker paused before
    // entering the kernel cannot renew after expiry. Readers continue
    // to enforce the old deadline until the reservation is confirmed.
    u64 now = monotonic_ns();
    u64 next = now + LEASE_NS;
    if (now >= old)
        next = 0;
    else if (next > rule->ceiling)
        next = rule->ceiling;
    if (__sync_val_compare_and_swap(&rule->deadline, pending, next) != pending)
        return 1;
    return next == 0;
}

char taru_license[] SEC("license") = "GPL";
