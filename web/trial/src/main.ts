// Inter, as the app and the site ship it, then the shared look (theme.css).
import '@fontsource-variable/inter';
import './theme.css';
import { mount } from 'svelte';
import App from './App.svelte';

mount(App, { target: document.getElementById('app')! });
