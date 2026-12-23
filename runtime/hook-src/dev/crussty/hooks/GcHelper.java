package dev.crussty.hooks;

import java.lang.management.ManagementFactory;

/**
 * The GC brick's Java-side arm (runtime/src/platform/gc.rs).
 *
 * MinHeapFreeRatio / MaxHeapFreeRatio are the two *manageable* HotSpot
 * flags the ergonomics consult after every full GC to decide heap shrink /
 * growth — settable at runtime through the HotSpot diagnostic MBean's
 * setVMOption (NOT as MBean attributes: OpenJDK 21 exposes them only as VM
 * options — an AttributeNotFoundException is what shaped this helper).
 * This class is defined into the SYSTEM class loader by gc.rs (not the
 * bootstrap loader like the probe classes): it references
 * com.sun.management / javax.management, platform-loader packages reachable
 * from the application loader.
 */
public final class GcHelper {
    private GcHelper() {
    }

    /** Apply a (MinHeapFreeRatio, MaxHeapFreeRatio) pair live. */
    public static void setHeapFreeRatios(int min, int max) {
        try {
            com.sun.management.HotSpotDiagnosticMXBean bean = ManagementFactory.getPlatformMXBean(com.sun.management.HotSpotDiagnosticMXBean.class);
            bean.setVMOption("MinHeapFreeRatio", String.valueOf(min));
            bean.setVMOption("MaxHeapFreeRatio", String.valueOf(max));
        } catch (Throwable t) {
            System.err.println("[crussty-runtime] GcHelper.setHeapFreeRatios(" + min + "," + max + "): " + t);
        }
    }

    public static long heapUsed() {
        return ManagementFactory.getMemoryMXBean().getHeapMemoryUsage().getUsed();
    }

    public static long heapCommitted() {
        return ManagementFactory.getMemoryMXBean().getHeapMemoryUsage().getCommitted();
    }

    public static long heapMax() {
        return ManagementFactory.getMemoryMXBean().getHeapMemoryUsage().getMax();
    }
}
