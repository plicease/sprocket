/* SPDX-License-Identifier: MIT */
/*
 * STORAGE_LIST and STORAGE_READ over the platform's disks (disk.h).
 *
 * A read first asks for the whole run of sectors in one operation, which
 * is how a floppy keeps up with its own rotation. If that fails, each
 * sector is read on its own, with the retries the host asked for and a
 * reset between attempts, so that every unit gets its own status: the
 * host can then record exactly which units failed. Unreadable units send
 * no data; the client never fills them in.
 */
#include <stdio.h>
#include <string.h>

#include "disk.h"
#include "proto.h"
#include "storage.h"

#define KIND_REMOVABLE 1
#define KIND_FIXED 2
#define ADDR_CHS 0x02
#define MODE_LINEAR 1
#define MODE_CHS 2
#define META_BIOS_DRIVE 1
#define META_DRIVE_GEOMETRY 2
#define META_VOLUMES 3
/* meta: the BIOS drive (tag, length, value) and the drive's geometry
 * (tag, length, cylinders u16, heads, sectors); then, when known, the
 * volumes (tag, length, flags, count, a serial u32 for each). */
#define META_LEN (3 + 6)
/* Volumes flag: an extended partition, whose drives are not listed. */
#define VOLUMES_EXTENDED 0x01
#define VOLUMES_MAX 4
#define VOLUMES_UNKNOWN 0xFF

static struct disk disks[DISK_MAX];
static uint8_t disk_count;
/* A sector for finding volumes. */
static uint8_t sector[DISK_SECTOR];

uint8_t storage_init(void)
{
    disk_count = disk_find(disks, DISK_MAX);
    return disk_count;
}

static void put16(uint8_t *p, uint16_t v)
{
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
}

static void put32(uint8_t *p, uint32_t v)
{
    put16(p, (uint16_t)v);
    put16(p + 2, (uint16_t)(v >> 16));
}

static int fail(uint8_t *class, uint8_t c)
{
    *class = c;
    return -1;
}

static uint32_t units(const struct disk *d)
{
    return (uint32_t)d->cylinders * d->heads * d->sectors;
}

static uint16_t get16(const uint8_t *p)
{
    return (uint16_t)(p[0] | (p[1] << 8));
}

static uint32_t get32(const uint8_t *p)
{
    return get16(p) | ((uint32_t)get16(p + 2) << 16);
}

/* The volume serial number in a FAT boot sector's extended BIOS parameter
 * block (DOS 4 and later), or 0 if it has none. */
static uint32_t boot_serial(const uint8_t *s)
{
    if (get16(s + 11) != DISK_SECTOR) {
        return 0;
    }
    if (get16(s + 0x16) == 0) { /* FAT32: after the 32-bit fields */
        return s[0x42] == 0x29 ? get32(s + 0x43) : 0;
    }
    return s[0x26] == 0x29 ? get32(s + 0x27) : 0;
}

/* Read linear sector unit of d into sector[], by its geometry. */
static int read_linear(const struct disk *d, uint32_t unit)
{
    uint32_t track;

    if (d->heads == 0 || d->sectors == 0 || unit >= units(d)) {
        return 0;
    }
    track = unit / d->sectors;
    return disk_read(d, (uint16_t)(track / d->heads), (uint8_t)(track % d->heads),
                     (uint8_t)(unit % d->sectors + 1), 1, sector)
           == DISK_OK;
}

/*
 * The volumes on d, as for the host's scan_volumes (src/native/storage.rs):
 * a floppy is one volume; a hard disk has one per primary partition in its
 * master boot record. An extended partition is not followed and is no
 * volume: it sets VOLUMES_EXTENDED in *flags. Fills serials (0 for a
 * volume without one) and returns how many, or VOLUMES_UNKNOWN if sector
 * 0 cannot be read.
 */
static uint8_t find_volumes(const struct disk *d, uint32_t *serials, uint8_t *flags)
{
    uint32_t start[VOLUMES_MAX];
    const uint8_t *e;
    uint8_t n = 0;
    uint8_t i;
    int table = 1;

    *flags = 0;
    if (!read_linear(d, 0)) {
        return VOLUMES_UNKNOWN;
    }
    if (d->removable) {
        serials[0] = boot_serial(sector);
        return 1;
    }
    if (sector[510] != 0x55 || sector[511] != 0xAA) {
        return 0;
    }
    for (i = 0; i < VOLUMES_MAX; i++) {
        e = sector + 446 + 16 * i;
        if (e[0] != 0 && e[0] != 0x80) {
            table = 0;
        }
        if (e[4] == 0x05 || e[4] == 0x0F || e[4] == 0x85) {
            *flags |= VOLUMES_EXTENDED;
        } else if (e[4] != 0) {
            start[n++] = get32(e + 8);
        }
    }
    /* Not a partition table: a disk formatted as one volume. */
    if (!table || (n == 0 && !*flags && (sector[0] == 0xEB || sector[0] == 0xE9)
                   && get16(sector + 11) == DISK_SECTOR)) {
        *flags = 0;
        serials[0] = boot_serial(sector);
        return 1;
    }
    for (i = 0; i < n; i++) {
        serials[i] = 0;
        if (start[i] != 0 && read_linear(d, start[i])) {
            serials[i] = boot_serial(sector);
        }
    }
    return n;
}

/* Fixed fields of a descriptor, after its length byte, through
 * first_sector. */
#define DESC_FIXED 14

static int list_request(uint8_t *out, uint16_t limit, uint8_t *class)
{
    uint16_t used = 1;
    uint8_t i;
    uint8_t v;
    uint8_t volumes;
    uint8_t flags;
    uint8_t meta;
    uint32_t serials[VOLUMES_MAX];
    uint8_t *p;
    size_t label;

    /* The disks again: a floppy may have been changed. */
    disk_count = disk_find(disks, DISK_MAX);
    out[0] = disk_count;
    for (i = 0; i < disk_count; i++) {
        label = strlen(disks[i].label);
        volumes = disks[i].cylinders ? find_volumes(&disks[i], serials, &flags)
                                     : VOLUMES_UNKNOWN;
        meta = (uint8_t)(META_LEN + (volumes == VOLUMES_UNKNOWN ? 0 : 4 + 4 * volumes));
        if (used + 1 + DESC_FIXED + 1 + meta + 1 + label > limit) {
            return fail(class, ERR_INVALID_REQUEST);
        }
        p = out + used;
        p[0] = (uint8_t)(DESC_FIXED + 1 + meta + 1 + label);
        p[1] = i;
        p[2] = disks[i].removable ? KIND_REMOVABLE : KIND_FIXED;
        p[3] = disks[i].cylinders ? ADDR_CHS : 0;
        put16(p + 4, DISK_SECTOR);
        put32(p + 6, units(&disks[i]));
        put16(p + 10, disks[i].cylinders);
        p[12] = disks[i].heads;
        p[13] = disks[i].sectors;
        p[14] = 1;
        p[15] = meta;
        p[16] = META_BIOS_DRIVE;
        p[17] = 1;
        p[18] = disks[i].bios;
        p[19] = META_DRIVE_GEOMETRY;
        p[20] = 4;
        put16(p + 21, disks[i].max_cylinders);
        p[23] = disks[i].max_heads;
        p[24] = disks[i].max_sectors;
        p += 25;
        if (volumes != VOLUMES_UNKNOWN) {
            p[0] = META_VOLUMES;
            p[1] = (uint8_t)(2 + 4 * volumes);
            p[2] = flags;
            p[3] = volumes;
            for (v = 0; v < volumes; v++) {
                put32(p + 4 + 4 * v, serials[v]);
            }
            p += 4 + 4 * volumes;
        }
        p[0] = (uint8_t)label;
        memcpy(p + 1, disks[i].label, label);
        used = (uint16_t)(used + 1 + out[used]);
    }
    return used;
}

static int read_request(const uint8_t *in, uint16_t in_len, uint8_t *out, uint16_t limit,
                        uint8_t *class)
{
    const struct disk *d;
    uint16_t cylinder;
    uint8_t head;
    uint8_t sector;
    uint8_t count;
    uint8_t retries;
    uint8_t status;
    uint8_t attempt;
    uint8_t i;
    uint8_t *data;
    uint8_t *next;

    if (in_len < 2) {
        return fail(class, ERR_INVALID_REQUEST);
    }
    if (in[1] == MODE_LINEAR) {
        return fail(class, ERR_UNSUPPORTED);
    }
    if (in[1] != MODE_CHS || in_len < 8 || in[0] >= disk_count) {
        return fail(class, ERR_INVALID_REQUEST);
    }
    d = &disks[in[0]];
    cylinder = (uint16_t)(in[2] | (in[3] << 8));
    head = in[4];
    sector = in[5];
    count = in[6];
    retries = in[7];
    /* Within the drive (the host may know the medium better than the
     * probe did), on one track, and fitting the response. */
    if (count == 0 || cylinder >= d->max_cylinders || head >= d->max_heads || sector == 0
        || sector - 1 + count > d->max_sectors
        || 1 + (uint32_t)count * (3 + DISK_SECTOR) > limit) {
        return fail(class, ERR_INVALID_REQUEST);
    }

    out[0] = count;
    data = out + 1 + 3 * count;
    status = disk_read(d, cylinder, head, sector, count, data);
    if (status == DISK_OK || status == DISK_CORRECTED) {
        for (i = 0; i < count; i++) {
            out[1 + 3 * i] = 0;
            /* Which sector was corrected is not known: all are suspect. */
            put16(out + 2 + 3 * i, status);
        }
        return 1 + count * (3 + DISK_SECTOR);
    }

    /* One sector at a time, for a status per unit. */
    next = data;
    for (i = 0; i < count; i++) {
        attempt = 0;
        do {
            disk_reset(d);
            status = disk_read(d, cylinder, head, (uint8_t)(sector + i), 1, next);
        } while (status != DISK_OK && status != DISK_CORRECTED && attempt++ < retries);
        if (status == DISK_OK || status == DISK_CORRECTED) {
            out[1 + 3 * i] = 0;
            next += DISK_SECTOR;
        } else {
            out[1 + 3 * i] = ERR_MEDIA_ERROR;
        }
        put16(out + 2 + 3 * i, status);
    }
    return (int)(next - out);
}

int storage_request(uint8_t kind, const uint8_t *in, uint16_t in_len, uint8_t *out,
                    uint16_t limit, uint8_t *class, uint16_t *code)
{
    *code = 0;
    switch (kind) {
    case MSG_STORAGE_LIST:
        return list_request(out, limit, class);
    case MSG_STORAGE_READ:
        return read_request(in, in_len, out, limit, class);
    default:
        return fail(class, ERR_UNSUPPORTED);
    }
}
