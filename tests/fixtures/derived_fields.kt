package fields

import library.Field

object Derive {
    fun <A, R> derived(f1: Field<A>, mapper: (A?) -> R): Field<R> {
        return object : Field<R>(f1) {
            override fun get() = mapper.invoke(f1.get())
        }
    }
    fun <A, B, R> derived(f1: Field<A>, f2: Field<B>, mapper: (A?, B?) -> R): Field<R> {
        return object : Field<R>(f1, f2) {
            override fun get() = mapper.invoke(f1.get(), f2.get())
        }
    }
    fun <A, B, C, R> derived(f1: Field<A>, f2: Field<B>, f3: Field<C>, mapper: (A?, B?, C?) -> R): Field<R> {
        return object : Field<R>(f1, f2, f3) {
            override fun get() = mapper.invoke(f1.get(), f2.get(), f3.get())
        }
    }
    fun <A, B, C, D, R> derived(f1: Field<A>, f2: Field<B>, f3: Field<C>, f4: Field<D>, mapper: (A?, B?, C?, D?) -> R): Field<R> {
        return object : Field<R>(f1, f2, f3, f4) {
            override fun get() = mapper.invoke(f1.get(), f2.get(), f3.get(), f4.get())
        }
    }
    fun <A, B, C, D, E, R> derived(f1: Field<A>, f2: Field<B>, f3: Field<C>, f4: Field<D>, f5: Field<E>, mapper: (A?, B?, C?, D?, E?) -> R): Field<R> {
        return object : Field<R>(f1, f2, f3, f4, f5) {
            override fun get() = mapper.invoke(f1.get(), f2.get(), f3.get(), f4.get(), f5.get())
        }
    }
    fun <A, B, C, D, E, F, R> derived(f1: Field<A>, f2: Field<B>, f3: Field<C>, f4: Field<D>, f5: Field<E>, f6: Field<F>, mapper: (A?, B?, C?, D?, E?, F?) -> R): Field<R> {
        return object : Field<R>(f1, f2, f3, f4, f5, f6) {
            override fun get() = mapper.invoke(f1.get(), f2.get(), f3.get(), f4.get(), f5.get(), f6.get())
        }
    }
}

object Watch {
    fun <T> watch(source: Field<T>, callback: (T?) -> Unit) {
        val reference = java.lang.ref.WeakReference(callback)
        reference.get()?.invoke(source.get())
    }
}
