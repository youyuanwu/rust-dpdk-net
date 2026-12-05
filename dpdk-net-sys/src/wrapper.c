#include "wrapper.h"
#include <rte_errno.h>
#include <string.h>

int rust_get_rte_errno(void) {
    return rte_errno;
}

void rust_set_rte_errno(int err) {
    rte_errno = err;
}

// Mbuf wrapper implementations
struct rte_mbuf* rust_pktmbuf_alloc(struct rte_mempool *mp) {
    return rte_pktmbuf_alloc(mp);
}

void rust_pktmbuf_free(struct rte_mbuf *m) {
    rte_pktmbuf_free(m);
}

char* rust_pktmbuf_mtod(struct rte_mbuf *m) {
    return rte_pktmbuf_mtod(m, char*);
}

uint16_t rust_pktmbuf_data_len(const struct rte_mbuf *m) {
    return rte_pktmbuf_data_len(m);
}

void rust_pktmbuf_set_data_len(struct rte_mbuf *m, uint16_t len) {
    m->data_len = len;
}

uint32_t rust_pktmbuf_pkt_len(const struct rte_mbuf *m) {
    return rte_pktmbuf_pkt_len(m);
}

void rust_pktmbuf_set_pkt_len(struct rte_mbuf *m, uint32_t len) {
    m->pkt_len = len;
}

uint16_t rust_pktmbuf_headroom(const struct rte_mbuf *m) {
    return rte_pktmbuf_headroom(m);
}

uint16_t rust_pktmbuf_tailroom(const struct rte_mbuf *m) {
    return rte_pktmbuf_tailroom(m);
}

char* rust_pktmbuf_append(struct rte_mbuf *m, uint16_t len) {
    return rte_pktmbuf_append(m, len);
}

char* rust_pktmbuf_prepend(struct rte_mbuf *m, uint16_t len) {
    return rte_pktmbuf_prepend(m, len);
}

char* rust_pktmbuf_adj(struct rte_mbuf *m, uint16_t len) {
    return rte_pktmbuf_adj(m, len);
}

int rust_pktmbuf_trim(struct rte_mbuf *m, uint16_t len) {
    return rte_pktmbuf_trim(m, len);
}

void rust_pktmbuf_reset(struct rte_mbuf *m) {
    rte_pktmbuf_reset(m);
}

uint16_t rust_pktmbuf_data_room_size(struct rte_mempool *mp) {
    return rte_pktmbuf_data_room_size(mp);
}

int rust_pktmbuf_copy_packet(const struct rte_mbuf *m, uint8_t *buffer, uint32_t len) {
    const void *data = rte_pktmbuf_read(m, 0, len, buffer);
    if (data == NULL)
        return -EINVAL;
    if (data != buffer)
        memcpy(buffer, data, len);
    return 0;
}

uint64_t rust_ip_frag_mbuf_size(const struct rte_mbuf *m, const struct rte_mempool *pool) {
    if (m->pool != pool || m->nb_segs != 1 || m->pkt_len != m->data_len ||
        !RTE_MBUF_DIRECT(m) || RTE_MBUF_HAS_EXTBUF(m) || rte_mbuf_refcnt_read(m) != 1)
        return 0;
    return (uint64_t)pool->elt_size + pool->header_size + pool->trailer_size;
}

struct rte_mbuf *rust_ipv4_frag_reassemble(struct rte_ip_frag_tbl *table,
    struct rte_ip_frag_death_row *death_row, struct rte_mbuf *m, uint64_t timestamp) {
    m->l2_len = RTE_ETHER_HDR_LEN;
    m->l3_len = sizeof(struct rte_ipv4_hdr);
    struct rte_ipv4_hdr *ip = rte_pktmbuf_mtod_offset(m, struct rte_ipv4_hdr *,
        RTE_ETHER_HDR_LEN);
    return rte_ipv4_frag_reassemble_packet(table, death_row, m, timestamp, ip);
}

uint16_t rust_eth_rx_burst(uint16_t port_id, uint16_t queue_id,
                           struct rte_mbuf **rx_pkts, uint16_t nb_pkts) {
    return rte_eth_rx_burst(port_id, queue_id, rx_pkts, nb_pkts);
}

uint16_t rust_eth_tx_burst(uint16_t port_id, uint16_t queue_id,
                           struct rte_mbuf **tx_pkts, uint16_t nb_pkts) {
    return rte_eth_tx_burst(port_id, queue_id, tx_pkts, nb_pkts);
}

unsigned rust_ring_enqueue_burst(struct rte_ring *ring, void *const *objects,
                                 unsigned count, unsigned *free_space) {
    return rte_ring_enqueue_burst(ring, objects, count, free_space);
}

unsigned rust_ring_dequeue_burst(struct rte_ring *ring, void **objects,
                                 unsigned count, unsigned *available) {
    return rte_ring_dequeue_burst(ring, objects, count, available);
}

unsigned rust_ring_count(const struct rte_ring *ring) {
    return rte_ring_count(ring);
}

uint32_t rust_softrss(uint32_t *input_tuple, uint32_t input_len,
                     const uint8_t *rss_key) {
    return rte_softrss(input_tuple, input_len, rss_key);
}

// Lcore wrapper implementations
unsigned rust_rte_lcore_id(void) {
    return rte_lcore_id();
}

unsigned rust_rte_get_main_lcore(void) {
    return rte_get_main_lcore();
}
