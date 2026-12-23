/* Bounded self-task probe: reasserts only its own captured policy. No other
 * process, daemon configuration, permission or global kernel value is touched. */
#include <mach/mach.h>
#include <mach/task_policy.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

enum { ROUNDS = 9, ITERATIONS = 500 };

static uint64_t nanos(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &ts) != 0) exit(2);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int compare(const void *left, const void *right) {
    const double a = *(const double *)left, b = *(const double *)right;
    return (a > b) - (a < b);
}

static int read_policy(task_t task, struct task_qos_policy *policy) {
    mach_msg_type_number_t count = TASK_QOS_POLICY_COUNT;
    boolean_t defaults = FALSE;
    return task_policy_get(task, TASK_OVERRIDE_QOS_POLICY, (task_policy_t)policy,
                           &count, &defaults) == KERN_SUCCESS &&
           count == TASK_QOS_POLICY_COUNT && !defaults;
}

int main(void) {
    const task_t task = mach_task_self();
    struct task_qos_policy original;
    if (!read_policy(task, &original)) return 3;
    double writes[ROUNDS], reads[ROUNDS];
    for (int round = 0; round < ROUNDS; ++round) {
        /* Alternate order to reduce simple warmup/order bias. This is a
         * syscall microbenchmark, not a user-fluidity experiment. */
        for (int turn = 0; turn < 2; ++turn) {
            const int reading = (round + turn) & 1;
            const uint64_t start = nanos();
            for (int n = 0; n < ITERATIONS; ++n) {
                if (reading) {
                    struct task_qos_policy observed;
                    if (!read_policy(task, &observed)) return 4;
                    if (observed.task_latency_qos_tier != original.task_latency_qos_tier ||
                        observed.task_throughput_qos_tier != original.task_throughput_qos_tier)
                        return 5;
                } else if (task_policy_set(task, TASK_OVERRIDE_QOS_POLICY,
                           (task_policy_t)&original, TASK_QOS_POLICY_COUNT) != KERN_SUCCESS) {
                    return 6;
                }
            }
            const double elapsed = (double)(nanos() - start) / ITERATIONS;
            if (reading) reads[round] = elapsed; else writes[round] = elapsed;
        }
    }
    qsort(writes, ROUNDS, sizeof(double), compare);
    qsort(reads, ROUNDS, sizeof(double), compare);
    struct task_qos_policy after;
    if (!read_policy(task, &after) ||
        after.task_latency_qos_tier != original.task_latency_qos_tier ||
        after.task_throughput_qos_tier != original.task_throughput_qos_tier) return 7;
    printf("{\"scope\":\"self-task-syscall-only\",\"rounds\":%d,"
           "\"calls_per_round\":%d,\"set_median_ns\":%.1f,"
           "\"get_median_ns\":%.1f,\"policy_unchanged\":true}\n",
           ROUNDS, ITERATIONS, writes[ROUNDS/2], reads[ROUNDS/2]);
    return 0;
}
