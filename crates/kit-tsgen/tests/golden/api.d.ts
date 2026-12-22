// Shop API 1.2.0: TypeScript types of the OpenAPI document.
// Made by `kit-tsgen`; do not edit by hand.
// The shape is openapi-typescript 7's (paths, components, operations); named aliases come last.

export interface paths {
    "/files": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: {
            parameters: {
                query?: never;
                header?: never;
                path?: never;
                cookie?: never;
            };
            requestBody?: {
                content: {
                    "multipart/form-data": {
                        /** Format: binary */
                        file?: string;
                    };
                };
            };
            responses: {
                /** @description Stored */
                200: {
                    headers: {
                        [name: string]: unknown;
                    };
                    content?: never;
                };
            };
        };
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/notes": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post: operations["notes.create"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/orders": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * List orders
         * @description Newest first.
         *     Paged by cursor.
         */
        get: operations["orders.list"];
        put?: never;
        /** Place an order */
        post: operations["orders.create"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/orders/{order_id}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                order_id: string;
            };
            cookie?: never;
        };
        /** Fetch one order */
        get: operations["orders.get"];
        put?: never;
        post?: never;
        /**
         * @description Use the status update instead. *\/ stays safe in a comment
         * @deprecated
         */
        delete: operations["orders.cancel"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/types": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get: operations["types.list"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
}
export type webhooks = Record<string, never>;
export interface components {
    schemas: {
        Card: {
            last4: string;
        };
        ErrorBody: {
            error: {
                code: components["schemas"]["ErrorCode"];
                fields?: {
                    [key: string]: string;
                };
                message: string;
            };
        };
        ErrorCode: "not_found" | "invalid_input" | "unauthorized";
        /** @description An internally tagged enum: the tag stands beside the reference */
        Event: components["schemas"]["Order"] & {
            event: "ordered";
        } | components["schemas"]["Wallet"] & {
            event: "paid";
        };
        Money: {
            /**
             * Format: int64
             * @description Minor units
             */
            amount: number;
            currency: "IRR";
        };
        NewOrder: {
            gift?: boolean | null;
            items: {
                /** @default 1 */
                qty?: number;
                sku: string;
            }[];
        };
        Order: components["schemas"]["Money"] & {
            coupon?: string | null;
            /** Format: uuid */
            id: string;
            /** @deprecated */
            "legacy-id"?: number;
            meta?: {
                [key: string]: string;
            };
            note?: string | null;
            payment?: components["schemas"]["Card"] | components["schemas"]["Wallet"];
            ref?: string | number;
            status: components["schemas"]["OrderStatus"];
            tags?: string[];
        };
        OrderPage: {
            items: components["schemas"]["Order"][];
            next?: string | null;
        };
        /** @description Where the order is */
        OrderStatus: "pending" | "paid" | "shipped";
        /** @description When and how much */
        PricePoint: [string, components["schemas"]["Money"]];
        Record: {
            name?: string;
        };
        Wallet: {
            wallet_id: string;
        };
        "bad name": string;
    };
    responses: {
        /** @description The error envelope */
        Error: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/json": components["schemas"]["ErrorBody"];
            };
        };
    };
    parameters: never;
    requestBodies: {
        Note: {
            content?: {
                "application/json": components["schemas"]["Record"];
            };
        };
    };
    headers: never;
    pathItems: never;
}
export type $defs = Record<string, never>;
export interface operations {
    "notes.create": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: components["requestBodies"]["Note"];
        responses: {
            /** @description Stored */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
        };
    };
    "orders.list": {
        parameters: {
            query?: {
                /** @description Only this status */
                status?: components["schemas"]["OrderStatus"];
                limit?: number;
            };
            header?: {
                "X-Request-Id"?: string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description A page of orders */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OrderPage"];
                };
            };
            /** @description The error envelope */
            "default": components["responses"]["Error"];
        };
    };
    "orders.create": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NewOrder"];
            };
        };
        responses: {
            /** @description Created */
            201: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Order"];
                };
            };
            /** @description The error envelope */
            "4XX": components["responses"]["Error"];
        };
    };
    "orders.get": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                order_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description The order */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Order"];
                };
            };
            /** @description The error envelope */
            404: components["responses"]["Error"];
        };
    };
    "orders.cancel": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                order_id: string;
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Cancelled */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
        };
    };
    "types.list": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Reserved names */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Record"];
                };
            };
        };
    };
}

// Named aliases (not part of openapi-typescript's output): each schema by its name, and each
// operation's path parameters, query, JSON body and success body by its operationId in PascalCase.
export type Card = components["schemas"]["Card"];
export type ErrorBody = components["schemas"]["ErrorBody"];
/** every `code` of the `{"error":{...}}` envelope the document names */
export type ErrorCode = components["schemas"]["ErrorCode"];
export type Event = components["schemas"]["Event"];
export type Money = components["schemas"]["Money"];
export type NewOrder = components["schemas"]["NewOrder"];
export type Order = components["schemas"]["Order"];
export type OrderPage = components["schemas"]["OrderPage"];
export type OrderStatus = components["schemas"]["OrderStatus"];
export type PricePoint = components["schemas"]["PricePoint"];
export type Wallet = components["schemas"]["Wallet"];
/** POST /notes */
export type NotesCreateBody = NonNullable<NonNullable<operations["notes.create"]["requestBody"]>["content"]>["application/json"];
/** GET /orders: List orders */
export type OrdersListQuery = NonNullable<operations["orders.list"]["parameters"]["query"]>;
export type OrdersListResponse = operations["orders.list"]["responses"][200]["content"]["application/json"];
/** POST /orders: Place an order */
export type OrdersCreateBody = NonNullable<NonNullable<operations["orders.create"]["requestBody"]>["content"]>["application/json"];
export type OrdersCreateResponse = operations["orders.create"]["responses"][201]["content"]["application/json"];
/** GET /orders/{order_id}: Fetch one order */
export type OrdersGetPath = operations["orders.get"]["parameters"]["path"];
export type OrdersGetResponse = operations["orders.get"]["responses"][200]["content"]["application/json"];
/** DELETE /orders/{order_id} */
export type OrdersCancelPath = operations["orders.cancel"]["parameters"]["path"];
/** GET /types */
export type TypesListResponse = operations["types.list"]["responses"][200]["content"]["application/json"];
// no alias (the name is taken or not an identifier): Record, bad name
