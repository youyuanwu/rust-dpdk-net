#ifndef DPDK_WRAPPER_H
#define DPDK_WRAPPER_H

#define _GNU_SOURCE
#include <rte_config.h>
#include <rte_bus_vdev.h>
#include <rte_eal.h>
#include <rte_epoll.h>
#include <rte_eth_ring.h>
#include <rte_ethdev.h>
#include <rte_ip_frag.h>
#include <rte_mbuf.h>
#include <rte_lcore.h>
#include <rte_launch.h>
#include <rte_thash.h>

// Wrapper functions for accessing rte_errno (per-lcore macro)
int rust_get_rte_errno(void);
void rust_set_rte_errno(int err);

// Mbuf wrapper functions (for inline functions that bindgen can't handle)
struct rte_mbuf* rust_pktmbuf_alloc(struct rte_mempool *mp);
void rust_pktmbuf_free(struct rte_mbuf *m);
char* rust_pktmbuf_mtod(struct rte_mbuf *m);
uint16_t rust_pktmbuf_data_len(const struct rte_mbuf *m);
void rust_pktmbuf_set_data_len(struct rte_mbuf *m, uint16_t len);
uint32_t rust_pktmbuf_pkt_len(const struct rte_mbuf *m);
void rust_pktmbuf_set_pkt_len(struct rte_mbuf *m, uint32_t len);
uint16_t rust_pktmbuf_headroom(const struct rte_mbuf *m);
uint16_t rust_pktmbuf_tailroom(const struct rte_mbuf *m);
char* rust_pktmbuf_append(struct rte_mbuf *m, uint16_t len);
char* rust_pktmbuf_prepend(struct rte_mbuf *m, uint16_t len);
char* rust_pktmbuf_adj(struct rte_mbuf *m, uint16_t len);
int rust_pktmbuf_trim(struct rte_mbuf *m, uint16_t len);
void rust_pktmbuf_reset(struct rte_mbuf *m);
uint16_t rust_pktmbuf_data_room_size(struct rte_mempool *mp);
int rust_pktmbuf_copy_packet(const struct rte_mbuf *m, uint8_t *buffer, uint32_t len);
uint64_t rust_ip_frag_mbuf_size(const struct rte_mbuf *m, const struct rte_mempool *pool);
struct rte_mbuf *rust_ipv4_frag_reassemble(struct rte_ip_frag_tbl *table,
    struct rte_ip_frag_death_row *death_row, struct rte_mbuf *m, uint64_t timestamp);
static const uint32_t RUST_IP_FRAG_MAX_FRAG = RTE_LIBRTE_IP_FRAG_MAX_FRAG;

// Ethernet RX/TX burst wrappers (static inline functions)
uint16_t rust_eth_rx_burst(uint16_t port_id, uint16_t queue_id,
                           struct rte_mbuf **rx_pkts, uint16_t nb_pkts);
uint16_t rust_eth_tx_burst(uint16_t port_id, uint16_t queue_id,
                           struct rte_mbuf **tx_pkts, uint16_t nb_pkts);

unsigned rust_ring_enqueue_burst(struct rte_ring *ring, void *const *objects,
                                 unsigned count, unsigned *free_space);
unsigned rust_ring_dequeue_burst(struct rte_ring *ring, void **objects,
                                 unsigned count, unsigned *available);
unsigned rust_ring_count(const struct rte_ring *ring);
uint32_t rust_softrss(uint32_t *input_tuple, uint32_t input_len,
                     const uint8_t *rss_key);

// Lcore wrapper functions (for inline functions)
unsigned rust_rte_lcore_id(void);
unsigned rust_rte_get_main_lcore(void);

// RSS hash type constants (expanded from RTE_BIT64 macros for bindgen)
static const uint64_t RUST_RTE_ETH_RSS_IPV4 = RTE_ETH_RSS_IPV4;
static const uint64_t RUST_RTE_ETH_RSS_FRAG_IPV4 = RTE_ETH_RSS_FRAG_IPV4;
static const uint64_t RUST_RTE_ETH_RSS_NONFRAG_IPV4_TCP = RTE_ETH_RSS_NONFRAG_IPV4_TCP;
static const uint64_t RUST_RTE_ETH_RSS_NONFRAG_IPV4_UDP = RTE_ETH_RSS_NONFRAG_IPV4_UDP;
static const uint64_t RUST_RTE_ETH_RSS_NONFRAG_IPV4_SCTP = RTE_ETH_RSS_NONFRAG_IPV4_SCTP;
static const uint64_t RUST_RTE_ETH_RSS_NONFRAG_IPV4_OTHER = RTE_ETH_RSS_NONFRAG_IPV4_OTHER;
static const uint64_t RUST_RTE_ETH_RSS_IPV6 = RTE_ETH_RSS_IPV6;
static const uint64_t RUST_RTE_ETH_RSS_FRAG_IPV6 = RTE_ETH_RSS_FRAG_IPV6;
static const uint64_t RUST_RTE_ETH_RSS_NONFRAG_IPV6_TCP = RTE_ETH_RSS_NONFRAG_IPV6_TCP;
static const uint64_t RUST_RTE_ETH_RSS_NONFRAG_IPV6_UDP = RTE_ETH_RSS_NONFRAG_IPV6_UDP;
static const uint64_t RUST_RTE_ETH_RSS_NONFRAG_IPV6_SCTP = RTE_ETH_RSS_NONFRAG_IPV6_SCTP;
static const uint64_t RUST_RTE_ETH_RSS_NONFRAG_IPV6_OTHER = RTE_ETH_RSS_NONFRAG_IPV6_OTHER;
static const uint64_t RUST_RTE_ETH_RSS_IPV6_EX = RTE_ETH_RSS_IPV6_EX;
static const uint64_t RUST_RTE_ETH_RSS_IPV6_TCP_EX = RTE_ETH_RSS_IPV6_TCP_EX;
static const uint64_t RUST_RTE_ETH_RSS_IPV6_UDP_EX = RTE_ETH_RSS_IPV6_UDP_EX;
// Combined convenience macros
static const uint64_t RUST_RTE_ETH_RSS_IP = RTE_ETH_RSS_IP;
static const uint64_t RUST_RTE_ETH_RSS_TCP = RTE_ETH_RSS_TCP;
static const uint64_t RUST_RTE_ETH_RSS_UDP = RTE_ETH_RSS_UDP;

#endif // DPDK_WRAPPER_H
